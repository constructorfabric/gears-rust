//! Pricing resource labels and the deny-by-default PEP gate.

use authz_resolver_sdk::models::TenantMode;
use authz_resolver_sdk::pep::{AccessCheck, AccessRequest, ResourceType};
use authz_resolver_sdk::{AccessDenial, PolicyEnforcer};
use toolkit_security::{AccessScope, ScopeFilter, SecurityContext, pep_properties};
use uuid::Uuid;

/// Concrete PDP-visible pricing resources.
pub mod labels {
    use toolkit_gts::gts_id;
    pub const PRICE_BOOK: &str = gts_id!("cf.bss.pricing.price_book.v1~");
    pub const PRICE_BOOK_ENTRY: &str = gts_id!("cf.bss.pricing.price_book_entry.v1~");
    pub const PRICE: &str = gts_id!("cf.bss.pricing.price.v1~");
    pub const APPROVAL_UNIT: &str = gts_id!("cf.bss.pricing.approval_unit.v1~");
    pub const CONFIG: &str = gts_id!("cf.bss.pricing.config.v1~");
    /// A plan, its revisions and their items: one label, read and author (phase 3), and submit
    /// for a revision's approval (D-418), as `price:submit` is for a price.
    pub const PLAN: &str = gts_id!("cf.bss.pricing.plan.v1~");
    pub const ACCEPTANCE: &str = gts_id!("cf.bss.pricing.acceptance.v1~");
    pub const ALL: &[&str] = &[
        PRICE_BOOK,
        PRICE_BOOK_ENTRY,
        PRICE,
        APPROVAL_UNIT,
        CONFIG,
        PLAN,
        ACCEPTANCE,
    ];
}
/// Independent authoring and governance actions.
///
/// Every (label, action) pair a door enforces has its permission in `crate::gts::permissions::all()`
/// (D-526); a new pair adds its instance in the same change.
pub mod actions {
    pub const CREATE: &str = "create";
    pub const HOLD: &str = "hold";
    pub const READ: &str = "read";
    pub const AUTHOR: &str = "author";
    pub const SUBMIT: &str = "submit";
    pub const APPROVE: &str = "approve";
    pub const SETTINGS: &str = "settings";
    /// A platform service principal's read in an explicit tenant's catalog, which is not its
    /// own, with that catalog tenant as the decision's context tenant: one acceptance receipt or
    /// its fulfilment check (D-555), and the price and plan reads of the read contract (D-567).
    /// Each resource registers its own `service_read` permission.
    pub const SERVICE_READ: &str = "service_read";
    /// A platform service principal's acceptance of a sale in a seller's catalog, which is not
    /// its own tenant, decided with that catalog tenant as the decision's context tenant (D-572).
    pub const SERVICE_CREATE: &str = "service_create";
}
/// Resource descriptors retain tenant and resource constraints.
pub mod resource_types {
    use super::{ResourceType, SUPPORTED_PROPERTIES, labels};
    pub const ACCEPTANCE: ResourceType =
        ResourceType::from_static(labels::ACCEPTANCE, SUPPORTED_PROPERTIES);
    pub const PRICE_BOOK: ResourceType =
        ResourceType::from_static(labels::PRICE_BOOK, SUPPORTED_PROPERTIES);
    pub const PRICE_BOOK_ENTRY: ResourceType =
        ResourceType::from_static(labels::PRICE_BOOK_ENTRY, SUPPORTED_PROPERTIES);
    pub const PRICE: ResourceType = ResourceType::from_static(labels::PRICE, SUPPORTED_PROPERTIES);
    pub const APPROVAL_UNIT: ResourceType =
        ResourceType::from_static(labels::APPROVAL_UNIT, SUPPORTED_PROPERTIES);
    pub const CONFIG: ResourceType =
        ResourceType::from_static(labels::CONFIG, SUPPORTED_PROPERTIES);
    pub const PLAN: ResourceType = ResourceType::from_static(labels::PLAN, SUPPORTED_PROPERTIES);
}

/// Supported tenant and resource constraints for future doors.
pub const SUPPORTED_PROPERTIES: &[&str] =
    &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID];

/// Operands of one refused authorization attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeniedAttempt {
    /// The principal that was refused.
    pub subject_principal_id: Uuid,
    /// The tenant the principal belongs to — not necessarily the resource's.
    pub subject_tenant_id: Uuid,
    /// The authz label the gate asked about.
    pub resource_type: String,
    /// The action asked for.
    pub action: String,
    /// The specific resource, when the gate named one.
    pub resource_id: Option<Uuid>,
    /// The resource's owning tenant, on the write paths that anchor to one.
    pub owner_tenant_id: Option<Uuid>,
    /// Why, in the words the caller may be told.
    pub reason: String,
}

/// Error from the catalog authz gate.
#[derive(Debug, thiserror::Error)]
pub enum AuthzError {
    /// The PDP explicitly denied access (or returned uncompilable constraints).
    #[error("permission denied: {}", .0.reason)]
    Denied(Box<DeniedAttempt>),
    /// The PDP was unreachable or its response could not be compiled.
    #[error("authz unavailable: {0}")]
    Unavailable(String),
    /// The enforcer returned an outcome class this gate does not know: an
    /// internal failure (HTTP 500), never a denial or an unavailable PDP. The
    /// message is generic; the cause is logged where it is classified.
    #[error("authz internal failure: {0}")]
    Internal(String),
}

/// A denial from the PDP outcome: the PDP's own deny, or a permitted decision the
/// PEP refuses (an empty scope, uncompilable constraints). `reason` says which.
#[must_use]
pub fn pdp_denial(
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    resource_id: Option<Uuid>,
    owner_tenant_id: Option<Uuid>,
    reason: String,
) -> DeniedAttempt {
    DeniedAttempt {
        subject_principal_id: ctx.subject_id(),
        subject_tenant_id: ctx.subject_tenant_id(),
        resource_type: rt.name().to_owned(),
        action: action.to_owned(),
        resource_id,
        owner_tenant_id,
        reason,
    }
}

/// The denial this module decides itself: a call anchored to a tenant the compiled scope does not
/// contain, a write or a read in a named catalog (D-501, D-555, D-567). Its reason says which: a
/// `read` or `service_read` is not authorized to read there, any other action to write.
///
/// Separate from [`pdp_denial`] because the PDP allowed this one — the degraded
/// flat-`In` decision does not re-validate `owner_tenant_id`, so the refusal is
/// this gate's own and a denial record must not attribute it to the PDP.
#[must_use]
pub fn cross_tenant_denial(
    subject_principal_id: Uuid,
    subject_tenant_id: Uuid,
    rt: &ResourceType,
    action: &str,
    resource_id: Option<Uuid>,
    target_tenant: Uuid,
) -> DeniedAttempt {
    DeniedAttempt {
        subject_principal_id,
        subject_tenant_id,
        resource_type: rt.name().to_owned(),
        action: action.to_owned(),
        resource_id,
        owner_tenant_id: Some(target_tenant),
        reason: format!(
            "subject not authorized to {} resources owned by tenant {target_tenant}",
            if matches!(action, actions::READ | actions::SERVICE_READ) {
                "read"
            } else {
                "write"
            }
        ),
    }
}

/// Minimal, deterministic type-schema body for an authz label. Key order is
/// fixed by construction, so a re-registration is byte-identical — the registry
/// accepts identical duplicates and does not validate body richness.
fn authz_type_schema_json(gts_id: &str, title: &str) -> serde_json::Value {
    serde_json::json!({
        "$id": format!("gts://{gts_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": title,
        "type": "object",
    })
}

/// Stub type-schemas for every authz label ([`labels::ALL`]). The platform RBAC
/// role-definition validator resolves a rule's `target_type` through the
/// types-registry, so publishing these lets a custom catalog role target any
/// pricing authz label. They are published with the gear's declarations, which
/// the runtime admits before `init`; a refused document fails the boot.
#[must_use]
pub fn authz_label_type_schemas() -> Vec<serde_json::Value> {
    labels::ALL
        .iter()
        .map(|label| {
            authz_type_schema_json(
                label,
                &format!("BSS Plan & Price Modeling authz label {label}"),
            )
        })
        .collect()
}

/// The tenant a write's row is addressed to — the `OWNER_TENANT_ID` hint.
///
/// A type rather than a bare `Option<Uuid>`, because it sits beside [`ResourceRef`]
/// in [`access_scope`]'s parameter list and two `Option<Uuid>` in adjacent positions
/// are interchangeable to the compiler wherever a call passes both. Swapped, the
/// membership assertion tests a resource id against the caller's tenants and denies a
/// write it should have allowed, while the PDP authorizes against a resource that does
/// not exist — whose answer is the deployed policy's, not this gear's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerTenant(pub Uuid);

/// The resource a request names — the `RESOURCE_ID` property.
///
/// [`OwnerTenant`]'s counterpart, for its reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceRef(pub Uuid);

/// Shared PEP gate: asks the PDP whether `(resource_type, action)` is permitted
/// for `ctx`, returning the caller's compiled [`AccessScope`]. `resource_id`
/// pins a single-row op (`None` for collections).
///
/// `owner_tenant_id` is an optional `OWNER_TENANT_ID` resource-property hint
/// describing the *resource's* owning tenant:
/// - **Reads** pass `None` — the PDP derives the scope from the subject + role,
///   never from a caller-supplied tenant; the returned scope is the SQL filter.
/// - **Writes** pass `Some(target_tenant)` — the tenant the row is written to.
///   This is NOT self-validating at the PDP: the degraded flat-`In` decision
///   does not re-check `owner_tenant_id`, so this fn asserts `target_tenant` is
///   a member of the compiled scope and denies a cross-tenant target.
///
/// **Constraints are always required, and there is no parameter for it.** An
/// unconstrained *allow* on a read is every tenant's price book, and on a write it
/// leaves the target-membership assertion below with nothing to test — so both
/// authorizing paths need the same answer and neither has a reason to differ. Held
/// as a parameter it was a `false` away from fail-open at any one of the call
/// sites, spelled `true` at every one of them, and readable at none without a
/// `/* require_constraints */` comment beside it.
///
/// **The caller's tenant only (D-523).** Every request asks for
/// [`TenantMode::RootOnly`], so the PDP answers `EQ(owner_tenant_id, subject tenant)` and
/// never expands the subject's subtree. The gear serves one tenant's catalog and no other
/// tenant's, and every repository pins the caller's tenant beside the scope, so the subtree
/// added no row: it only cost an `IN` list of every descendant tenant, deleted ones
/// included, on every scope check — thousands of bind parameters under a root tenant with
/// thousands of descendants, and a deny once the PDP's expansion cap is crossed. An `EQ`
/// also stays decidable in memory, which [`scope_holds`] needs for `caller_can_approve`.
///
/// # Errors
///
/// [`AuthzError::Denied`] when the PDP denies or returns uncompilable
/// constraints; [`AuthzError::Unavailable`] when the PDP is unreachable.
pub async fn access_scope(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    owner_tenant_id: Option<OwnerTenant>,
    resource_id: Option<ResourceRef>,
) -> Result<AccessScope, AuthzError> {
    scope_in(
        enforcer,
        ctx,
        rt,
        action,
        owner_tenant_id,
        resource_id,
        None,
    )
    .await
}

/// The service path for reads and acceptance (D-555, D-567, D-571, D-572): a service principal's
/// single-target decision in a foreign catalog. The request names `catalog` as the
/// decision's context tenant, under [`TenantMode::RootOnly`], with its owner and, when the read
/// names one, the resource, so a root-homed principal is decided in the catalog's tenant rather
/// than its own (where D-523 would scope it). A list read (D-567) names no resource: the scope
/// then narrows the storage read as the caller's own `read` scope does. The returned scope must
/// hold `catalog`, as a write's must hold its target: a scope without it is refused here.
///
/// # Errors
///
/// As [`access_scope`].
pub async fn service_access_scope(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    catalog: OwnerTenant,
    resource_id: Option<ResourceRef>,
) -> Result<AccessScope, AuthzError> {
    scope_in(
        enforcer,
        ctx,
        rt,
        action,
        Some(catalog),
        resource_id,
        Some(catalog.0),
    )
    .await
}

/// Whether a read of `catalog`'s catalog by `ctx` takes the service read path (D-555, D-567):
/// the caller is a platform service subject ([`is_service_subject`]) homed in another tenant,
/// and the read names a tenant. A service subject of the catalog's own tenant keeps the `read`
/// gate there, as every caller of that tenant does (D-523), and so does a read naming a nil
/// tenant, which that gate refuses. The subject type only chooses the question: nothing is
/// trusted in-process. Each read authenticates its caller first, so a nil subject or subject
/// tenant is 401 before this is asked.
#[must_use]
pub fn takes_service_read(ctx: &SecurityContext, catalog: Uuid) -> bool {
    is_service_subject(ctx) && !catalog.is_nil() && ctx.subject_tenant_id() != catalog
}

/// Whether `ctx` is a platform service subject: the platform's service subject type, or its
/// pre-rename spelling, which an account provisioned before the rename may still carry.
#[must_use]
pub fn is_service_subject(ctx: &SecurityContext) -> bool {
    ctx.subject_type()
        .is_some_and(|t| SERVICE_SUBJECT_TYPES.contains(&t))
}

/// The platform service subject types (D-555).
pub const SERVICE_SUBJECT_TYPES: [&str; 2] = [
    toolkit_gts::gts_id!("cf.core.security.subject_service.v1~"),
    toolkit_gts::gts_id!("cf.core.security.subject_service_principal.v1~"),
];

/// [`access_scope`] and [`service_access_scope`]: `context_tenant`, when given, is the
/// decision's context tenant.
async fn scope_in(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    owner_tenant_id: Option<OwnerTenant>,
    resource_id: Option<ResourceRef>,
    context_tenant: Option<Uuid>,
) -> Result<AccessScope, AuthzError> {
    let owner_tenant_id = owner_tenant_id.map(|t| t.0);
    let resource_id = resource_id.map(|r| r.0);
    let request = request_for(owner_tenant_id, resource_id, context_tenant);
    let scope = enforcer
        .access_scope_with(ctx, rt, action, resource_id, &request)
        .await
        .map_err(|e| enforcer_failure(ctx, rt, action, resource_id, owner_tenant_id, &e))?;
    target_held(ctx, rt, action, resource_id, owner_tenant_id, scope)
}

/// Check each id within the deployment's resolver limit. Execute every check in
/// the current batch so each denial retains its id. Stop before the next batch
/// on the first refusal and never return a partial list of grants.
///
/// # Errors
/// As [`access_scope`] for each id, including the owner constraint.
pub async fn access_scopes(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    owner_tenant_id: OwnerTenant,
    ids: &[Uuid],
    batch_size: std::num::NonZeroUsize,
) -> Result<Vec<AccessScope>, AuthzError> {
    let owner = Some(owner_tenant_id.0);
    // Match service_access_scope for every plan in the batch. Ordinary reads
    // must still be decided in the caller's tenant, even with an owner hint.
    let context_tenant = (action == actions::SERVICE_READ).then_some(owner_tenant_id.0);
    let mut scopes = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(batch_size.get().min(authz_resolver_sdk::MAX_BATCH_ITEMS)) {
        let checks: Vec<AccessCheck<'_>> = chunk
            .iter()
            .map(|id| AccessCheck {
                resource: rt,
                action,
                resource_id: Some(*id),
                request: request_for(owner, Some(*id), context_tenant),
            })
            .collect();
        let granted = enforcer
            .access_scope_execute_all(ctx, &checks)
            .await
            .map_err(|error| {
                tracing::warn!(
                    target: "pricing.authz.batch",
                    subject_id = %ctx.subject_id(), resource_type = %rt.name(), action,
                    owner_tenant_id = ?owner, resource_ids = ?chunk, %error,
                    "pricing authorization batch failed"
                );
                evaluation_failure(&error)
            })?;
        for (id, result) in chunk.iter().zip(granted) {
            let scope = result
                .map_err(|e| enforcer_failure(ctx, rt, action, Some(*id), owner, &e.into()))?;
            scopes.push(target_held(ctx, rt, action, Some(*id), owner, scope)?);
        }
    }
    Ok(scopes)
}

/// The request every gate of this module sends: constraints required, the caller's tenant only
/// (D-523), the owner and resource hints when given, and `context_tenant` as the decision's
/// context tenant when given.
fn request_for(
    owner_tenant_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    context_tenant: Option<Uuid>,
) -> AccessRequest {
    let mut request = AccessRequest::new()
        .require_constraints(true)
        .tenant_mode(TenantMode::RootOnly);
    if let Some(tenant) = context_tenant {
        request = request.context_tenant_id(tenant);
    }
    if let Some(tenant) = owner_tenant_id {
        request = request.resource_property(pep_properties::OWNER_TENANT_ID, tenant);
    }
    if let Some(rid) = resource_id {
        request = request.resource_property(pep_properties::RESOURCE_ID, rid);
    }
    request
}

/// An enforcer failure as this module classifies it: a denial (logged), an unreachable PDP, or
/// an internal failure.
fn enforcer_failure(
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    resource_id: Option<Uuid>,
    owner_tenant_id: Option<Uuid>,
    e: &authz_resolver_sdk::EnforcerError,
) -> AuthzError {
    match e {
        authz_resolver_sdk::EnforcerError::AccessDenied(AccessDenial::Pdp { reason }) => {
            let reason = reason.as_ref().map_or_else(
                || e.to_string(),
                |dr| match &dr.details {
                    Some(details) => format!("{}: {details}", dr.error_code),
                    None => dr.error_code.clone(),
                },
            );
            denied(pdp_denial(
                ctx,
                rt,
                action,
                resource_id,
                owner_tenant_id,
                reason,
            ))
        }
        // A PEP-local refusal carries no PDP reason; its Display names it.
        authz_resolver_sdk::EnforcerError::AccessDenied(_) => denied(pdp_denial(
            ctx,
            rt,
            action,
            resource_id,
            owner_tenant_id,
            e.to_string(),
        )),
        authz_resolver_sdk::EnforcerError::CompileFailed(compile_err) => {
            // The compiler diagnostic names PDP predicates and properties — an
            // internal detail, not something the PDP told the caller. It goes
            // server-side only, with the same operands [`denied`] logs for a PDP
            // denial, so this line can be tied back to the 403 it explains. The
            // caller gets a stable machine token distinct from an actual PDP
            // denial, rather than the leaking diagnostic.
            tracing::warn!(
                target: "pricing.authz.deny",
                subject_principal_id = %ctx.subject_id(),
                subject_tenant_id = %ctx.subject_tenant_id(),
                resource_type = %rt.name(),
                action,
                resource_id = ?resource_id,
                owner_tenant_id = ?owner_tenant_id,
                error = %compile_err,
                "authz constraint compilation failed"
            );
            AuthzError::Denied(Box::new(pdp_denial(
                ctx,
                rt,
                action,
                resource_id,
                owner_tenant_id,
                "constraint_compilation_failed".to_owned(),
            )))
        }
        authz_resolver_sdk::EnforcerError::EvaluationFailed(error) => {
            tracing::warn!(target: "pricing.authz.evaluation", subject_id = %ctx.subject_id(),
                resource_type = %rt.name(), action, ?resource_id, ?owner_tenant_id, %error,
                "pricing authorization evaluation failed");
            evaluation_failure(error)
        }
        unknown => {
            tracing::error!(
                target: "pricing.authz.internal",
                subject_id = %ctx.subject_id(), resource_type = %rt.name(), action,
                ?resource_id, ?owner_tenant_id, error = %unknown,
                "authz failed with an unknown outcome"
            );
            AuthzError::Internal("authorization failed with an unknown outcome".to_owned())
        }
    }
}

/// Rate limiting, transport outages and timeouts can recover on retry.
fn evaluation_failure(error: &toolkit_canonical_errors::CanonicalError) -> AuthzError {
    if matches!(error.status_code(), 429 | 503 | 504) {
        return AuthzError::Unavailable(error.to_string());
    }
    AuthzError::Internal("authorization evaluation failed".to_owned())
}

fn target_held(
    ctx: &SecurityContext,
    rt: &ResourceType,
    action: &str,
    resource_id: Option<Uuid>,
    owner_tenant_id: Option<Uuid>,
    scope: AccessScope,
) -> Result<AccessScope, AuthzError> {
    // Write paths anchor to a target tenant: the degraded flat-`In` PDP decision
    // does NOT re-validate `owner_tenant_id`, so assert the target is a member of
    // the compiled scope here — a target outside the caller's authorized tenants is
    // a cross-tenant write and is denied. A read in a named catalog (D-501, D-555,
    // D-567) passes its catalog tenant too and must hold it in the same way; other
    // reads pass `owner_tenant_id = None` and use the scope as the SQL filter.
    // `Some(target)` is the whole of what selects this check.
    if let Some(target) = owner_tenant_id
        && !scope.contains_uuid(pep_properties::OWNER_TENANT_ID, target)
    {
        return Err(denied(cross_tenant_denial(
            ctx.subject_id(),
            ctx.subject_tenant_id(),
            rt,
            action,
            resource_id,
            target,
        )));
    }
    Ok(scope)
}

/// A denial is an empty scope. An unreachable PDP stays unavailable (D-497).
pub async fn grant_scope(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    action: &str,
) -> Result<AccessScope, AuthzError> {
    match access_scope(
        enforcer,
        ctx,
        &resource_types::APPROVAL_UNIT,
        action,
        Some(OwnerTenant(ctx.subject_tenant_id())),
        None,
    )
    .await
    {
        Ok(scope) => Ok(scope),
        Err(AuthzError::Denied(_)) => Ok(AccessScope::deny_all()),
        Err(error @ (AuthzError::Unavailable(_) | AuthzError::Internal(_))) => Err(error),
    }
}

/// Whether `scope` admits this unit. A filter that cannot be decided in memory does not.
#[must_use]
pub fn scope_holds(scope: &AccessScope, tenant: Uuid, id: Uuid) -> bool {
    if scope.is_unconstrained() {
        return true;
    }
    if scope.is_deny_all() {
        return false;
    }
    scope.constraints().iter().any(|constraint| {
        let filters = constraint.filters();
        !filters.is_empty()
            && filters
                .iter()
                .all(|filter| filter_holds(filter, tenant, id))
    })
}

fn filter_holds(filter: &ScopeFilter, tenant: Uuid, id: Uuid) -> bool {
    if !filter.is_representable_in_memory() {
        return false;
    }
    let wanted = match filter.property() {
        pep_properties::OWNER_TENANT_ID => tenant,
        pep_properties::RESOURCE_ID => id,
        _ => return false,
    };
    filter
        .values()
        .iter()
        .any(|value| value.as_uuid() == Some(wanted))
}

/// A denial with its operands in the log (PS-17): the 403 carries only the reason, and the
/// canonical middleware logs only the status and the path. Target `pricing.authz.deny`, as the
/// constraint compilation failure.
fn denied(attempt: DeniedAttempt) -> AuthzError {
    tracing::warn!(
        target: "pricing.authz.deny",
        subject_principal_id = %attempt.subject_principal_id,
        subject_tenant_id = %attempt.subject_tenant_id,
        resource_type = %attempt.resource_type,
        action = %attempt.action,
        resource_id = ?attempt.resource_id,
        owner_tenant_id = ?attempt.owner_tenant_id,
        reason = %attempt.reason,
        "authorization denied"
    );
    AuthzError::Denied(Box::new(attempt))
}

#[cfg(test)]
#[path = "authz_tests.rs"]
mod authz_tests;

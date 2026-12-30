// Updated: 2026-12-30 by Constructor Tech
//! Authorization policy-enforcement helpers for typed credentials.
//!
//! Evaluates the PDP once per action on the base credential type and converts
//! the decision into an [`AccessScope`] (tenant plus row predicates on the
//! credential type and the reference) or a fail-closed domain error. Create
//! evaluates the requested concrete type instead.
//!
//! The PDP names credential types by GTS type id ([`GTS_TYPE_ID_PROP`]); the
//! rows store the UUIDs the types-registry assigned to them. [`PdpScope`] is a
//! decision that still carries the ids: [`PdpScope::resolve_types`] is the
//! only way to an [`AccessScope`] the repository can enforce.

use std::collections::{HashMap, HashSet};

use ::gts::GtsTypeId;
use authz_resolver_sdk::pep::{
    AccessDenial, AccessRequest, EnforcerError, PolicyEnforcer, ResourceType,
};
use credstore_sdk::CREDENTIAL_RESOURCE_TYPE;
use toolkit_macros::domain_model;
use toolkit_security::{
    AccessScope, ScopeConstraint, ScopeFilter, ScopeValue, SecurityContext, pep_properties,
};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::secret::type_resolver::SecretTypeResolver;

/// PDP property carrying the credential's concrete type (ADR-0010). Its
/// values are canonical GTS type ids, as strings, matched exactly: an id does
/// not cover its subtypes. The name is provisional until #7071 settles the
/// platform convention for subtype-scoped authorization. No column is mapped
/// to it: [`PdpScope::resolve_types`] rewrites a constraint on it
/// into one on [`SECRET_TYPE_PROP`].
pub const GTS_TYPE_ID_PROP: &str = "gts_type_id";

/// Internal scope property for the type UUID the row stores; the entity maps
/// it to the `secret_type_uuid` column, so a filter on it compiles to a SQL
/// predicate. It is never advertised to the PDP: the PEP discards an
/// alternative that constrains it, and refuses access when none is left.
pub const SECRET_TYPE_PROP: &str = "secret_type";

/// PDP property carrying the credential's reference (its per-tenant name).
/// Per-instance grants are expressed by reference, not by record id: a
/// re-created record gets a new id, so an id-based grant would silently stop
/// matching. The entity maps it to the `reference` column.
pub const REFERENCE_PROP: &str = "reference";

/// The row properties an enforceable scope may constrain besides the tenant.
const ROW_PROPS: [&str; 2] = [SECRET_TYPE_PROP, REFERENCE_PROP];

/// PDP resource for every operation on an **existing** credential: the base
/// credential type. One evaluation per action decides which credential types
/// the caller may touch - the PDP answers with a constraint on
/// [`GTS_TYPE_ID_PROP`] - so the number of evaluations never depends on how
/// many types exist or which ones the tenant holds (ADR-0010).
pub const CREDENTIAL_RESOURCE: ResourceType = ResourceType::from_static(
    CREDENTIAL_RESOURCE_TYPE,
    &[
        pep_properties::OWNER_TENANT_ID,
        GTS_TYPE_ID_PROP,
        REFERENCE_PROP,
    ],
);

/// PDP resource type for a concrete credential type: the full derived GTS id
/// (design §5.4), e.g.
/// `gts.cf.core.credstore.credential.v1~cf.core.credstore.api_key.v1~`.
///
/// Used only by **create**, where the type comes from the request and no row
/// exists yet to constrain; every other operation evaluates
/// [`CREDENTIAL_RESOURCE`]. The type is the resource itself here, so
/// [`GTS_TYPE_ID_PROP`] is not advertised: an alternative that constrains it
/// is discarded, and the create is refused when none is left. The id comes from the per-operation
/// types-registry resolution
/// ([`crate::domain::secret::type_resolver::ResolvedSecretType::gts_id`]),
/// so dynamically registered types are addressable without a release.
#[must_use]
pub fn credential_type_resource(gts_id: &str) -> ResourceType {
    ResourceType::new(
        gts_id.to_owned(),
        &[pep_properties::OWNER_TENANT_ID, REFERENCE_PROP],
    )
}

/// The six PDP actions ADR-0004 replaces the shipped `read`/`write`/`delete`
/// with: plain verbs for the record, `_secret`-suffixed verbs for the value.
/// `LIST` is evaluated by the collection read (Phase 3, ADR-0005) — defined
/// here now so the vocabulary is complete and stable.
pub mod actions {
    /// Collection read (Phase 3). Also implied by `read` (a record reader
    /// can list what it can read), per the action implications in the PRD.
    pub const LIST: &str = "list";
    /// Point read of the credential record (`GET /credentials/{ref}`).
    pub const READ: &str = "read";
    /// `PUT`/`PATCH` of any metadata field (`sharing`, `fallback`,
    /// `expires_at`, `secret_type` on replace).
    pub const WRITE: &str = "write";
    /// `DELETE /credentials/{ref}`.
    pub const DELETE: &str = "delete";
    /// Point read of the value: `GET /credentials/{ref}` (or the collection)
    /// with `value` named in `$select` (ADR-0004, "Read actions follow the projection").
    pub const READ_SECRET: &str = "read_secret";
    /// `PUT`/`PATCH` of the `value` field.
    pub const WRITE_SECRET: &str = "write_secret";
}

/// Map a PEP enforcement failure to a domain error (fail-closed).
/// `Denied` / `CompileFailed` → `AccessDenied` (403); `EvaluationFailed` → `ServiceUnavailable` (503).
#[must_use]
pub fn map_enforcer_err(err: EnforcerError) -> DomainError {
    match err {
        EnforcerError::EvaluationFailed(source) => DomainError::ServiceUnavailable {
            detail: "authorization evaluation failed".to_owned(),
            retry_after: None,
            cause: Some(Box::new(EnforcerError::EvaluationFailed(source))),
        },
        // Refusals, compile failures and any outcome class added later:
        // fail closed.
        err => DomainError::AccessDenied {
            cause: Some(Box::new(err)),
        },
    }
}

/// A PDP decision whose credential-type constraints still name GTS type ids.
///
/// It is not an [`AccessScope`] on purpose: the ids match nothing the rows
/// store, so [`Self::resolve_types`] has to run before anything is enforced.
#[domain_model]
#[derive(Debug, Clone)]
#[must_use]
pub struct PdpScope(AccessScope);

impl PdpScope {
    /// The enforceable scope: every constraint on [`GTS_TYPE_ID_PROP`] becomes
    /// one on [`SECRET_TYPE_PROP`], in the same branch, with the UUIDs the
    /// types-registry assigned to the ids. The distinct ids of the decision are
    /// resolved with one SDK call, in batches of up to 100 ids; a decision that
    /// names no type makes none.
    ///
    /// # Errors
    ///
    /// * `AccessDenied` - a constraint on the type is not an `eq`/`in` over
    ///   GTS type ids, or no branch admits any row once the ids are resolved
    ///   (the same answer as for a decision whose every set is empty).
    /// * `ServiceUnavailable` - the types-registry cannot resolve the ids.
    pub async fn resolve_types(
        self,
        types: &dyn SecretTypeResolver,
    ) -> Result<AccessScope, DomainError> {
        let scope = resolve_type_filters(self.0, types).await?;
        if scope.matches_nothing() {
            return Err(map_enforcer_err(EnforcerError::AccessDenied(
                AccessDenial::ScopeMatchesNothing,
            )));
        }
        Ok(scope)
    }
}

/// Returns the PDP decision for `action` on `resource` for the caller's
/// tenant.
///
/// # Errors
///
/// Returns `DomainError::AccessDenied` if the PDP denies access or fails to compile constraints.
/// Returns `DomainError::ServiceUnavailable` if the PDP evaluation call fails.
pub async fn scope_for(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    resource: &ResourceType,
    action: &str,
) -> Result<PdpScope, DomainError> {
    let tenant = ctx.subject_tenant_id();
    let request = AccessRequest::new()
        .resource_property(pep_properties::OWNER_TENANT_ID, tenant)
        .require_constraints(true);
    let scope = enforcer
        .access_scope_with(ctx, resource, action, None, &request)
        .await
        .map_err(map_enforcer_err)?;
    Ok(PdpScope(normalize_reference_filters(&scope)))
}

/// A decision this gear cannot enforce as the PDP stated it: refuse access
/// rather than drop the restriction.
fn unusable_type_filter(detail: String) -> DomainError {
    tracing::warn!(
        property = GTS_TYPE_ID_PROP,
        %detail,
        "PDP constraint on the credential type is not enforceable (fail-closed)"
    );
    DomainError::AccessDenied {
        cause: Some(detail.into()),
    }
}

/// The GTS type ids a filter on [`GTS_TYPE_ID_PROP`] names.
///
/// `AccessDenied` unless the filter is an `Eq`/`In` whose every value is a
/// string holding a GTS type id. The PEP turns a UUID-shaped string into
/// `ScopeValue::Uuid`, so a PDP still answering with UUIDs is refused too.
fn type_ids_of(filter: &ScopeFilter) -> Result<Vec<GtsTypeId>, DomainError> {
    if !matches!(filter, ScopeFilter::Eq(_) | ScopeFilter::In(_)) {
        return Err(unusable_type_filter(
            "only `eq` and `in` are supported on the credential type".to_owned(),
        ));
    }
    filter
        .values()
        .iter()
        .map(|value| match value {
            ScopeValue::String(raw) => GtsTypeId::try_new(raw)
                .map_err(|e| unusable_type_filter(format!("not a GTS type id: {e}"))),
            other => Err(unusable_type_filter(format!(
                "a GTS type id string is required, got {other:?}"
            ))),
        })
        .collect()
}

/// Rewrite every [`GTS_TYPE_ID_PROP`] filter of `scope` into a
/// [`SECRET_TYPE_PROP`] filter over type UUIDs (see
/// [`PdpScope::resolve_types`]).
///
/// The shape of the scope is kept: each filter is replaced inside its own
/// branch and every other filter is untouched. An id the registry does not
/// know matches no row, so it is left out of the set; a set with nothing left
/// stays as an empty `In`, which makes its branch admit nothing. The filter is
/// never removed: a branch without one covers every type.
async fn resolve_type_filters(
    scope: AccessScope,
    types: &dyn SecretTypeResolver,
) -> Result<AccessScope, DomainError> {
    if !scope.has_property(GTS_TYPE_ID_PROP) {
        return Ok(scope);
    }

    let mut seen = HashSet::new();
    let mut distinct = Vec::new();
    for filter in scope
        .constraints()
        .iter()
        .flat_map(ScopeConstraint::filters)
    {
        if filter.property() != GTS_TYPE_ID_PROP {
            continue;
        }
        for id in type_ids_of(filter)? {
            if seen.insert(id.clone()) {
                distinct.push(id);
            }
        }
    }
    let uuids = types.resolve_type_uuids(&distinct).await?;

    let mut constraints = Vec::with_capacity(scope.constraints().len());
    for constraint in scope.constraints() {
        let mut filters = Vec::with_capacity(constraint.filters().len());
        for filter in constraint.filters() {
            filters.push(if filter.property() == GTS_TYPE_ID_PROP {
                type_uuid_filter(&type_ids_of(filter)?, &uuids)?
            } else {
                filter.clone()
            });
        }
        constraints.push(ScopeConstraint::new(filters));
    }
    Ok(AccessScope::from_constraints(constraints))
}

/// `In(secret_type, <UUIDs of ids>)`, without the unregistered ids.
fn type_uuid_filter(
    ids: &[GtsTypeId],
    uuids: &HashMap<GtsTypeId, Option<Uuid>>,
) -> Result<ScopeFilter, DomainError> {
    let mut resolved = Vec::with_capacity(ids.len());
    for id in ids {
        match uuids.get(id) {
            Some(Some(uuid)) => resolved.push(*uuid),
            Some(None) => tracing::debug!(
                type_id = %id,
                "PDP constraint names a credential type that is not registered; it matches nothing"
            ),
            // The resolver answers every id it is asked about.
            None => {
                return Err(DomainError::ServiceUnavailable {
                    detail: "types-registry left a credential type unanswered".to_owned(),
                    retry_after: None,
                    cause: None,
                });
            }
        }
    }
    if resolved.is_empty() {
        // Visible on purpose: most likely a typo or a stale type in a role.
        let type_ids: Vec<&str> = ids.iter().map(AsRef::as_ref).collect();
        tracing::warn!(
            ?type_ids,
            "PDP constraint names only credential types that are not registered; \
             its alternative grants nothing"
        );
    }
    Ok(ScopeFilter::in_uuids(SECRET_TYPE_PROP, resolved))
}

/// Rewrite an `Eq`/`In` filter on [`REFERENCE_PROP`] so its values are
/// `ScopeValue::String`: the PEP compiler turns a UUID-shaped string into
/// `ScopeValue::Uuid`, which SQL would bind as a uuid parameter against the
/// text `reference` column. A UUID becomes its lowercase hyphenated string.
/// Every other filter is returned unchanged.
fn normalize_reference_filter(filter: &ScopeFilter) -> ScopeFilter {
    if filter.property() != REFERENCE_PROP {
        return filter.clone();
    }
    let to_string = |v: &ScopeValue| match v {
        ScopeValue::Uuid(u) => ScopeValue::String(u.hyphenated().to_string()),
        other => other.clone(),
    };
    match filter {
        ScopeFilter::Eq(f) => ScopeFilter::eq(REFERENCE_PROP, to_string(f.value())),
        ScopeFilter::In(f) => {
            ScopeFilter::r#in(REFERENCE_PROP, f.values().iter().map(to_string).collect())
        }
        other => other.clone(),
    }
}

/// `normalize_reference_filter` over every filter of a PDP scope.
#[must_use]
pub fn normalize_reference_filters(scope: &AccessScope) -> AccessScope {
    if scope.is_unconstrained() || scope.constraints().is_empty() {
        return scope.clone();
    }
    AccessScope::from_constraints(
        scope
            .constraints()
            .iter()
            .map(|c| {
                ScopeConstraint::new(c.filters().iter().map(normalize_reference_filter).collect())
            })
            .collect(),
    )
}

// ── Scope algebra over the tenant and row properties ────────────────────────

/// Whether a single constraint affirms `tenant`, ignoring the row properties.
///
/// Fail-closed tenant gate: every non-row filter must be a plain
/// `owner_tenant_id` `Eq`/`In` containing `tenant`, and at least one such
/// filter must be present. A sibling filter that narrows below tenant
/// granularity (`owner_id`, `id`, group membership, ...) or one this gate
/// cannot evaluate makes the constraint non-admitting. Row filters narrow
/// rows, not tenants - they are applied by SQL (or [`RowClamp`]).
fn constraint_admits_tenant(constraint: &ScopeConstraint, tenant: Uuid) -> bool {
    let mut affirmed = false;
    for filter in constraint.filters() {
        if ROW_PROPS.contains(&filter.property()) {
            continue;
        }
        if filter.property() != pep_properties::OWNER_TENANT_ID {
            return false;
        }
        match filter {
            ScopeFilter::Eq(_) | ScopeFilter::In(_)
                if filter.values().iter().any(|v| v.as_uuid() == Some(tenant)) =>
            {
                affirmed = true;
            }
            // Structured subtree/group predicates are a capability-contract
            // breach (credstore advertises no capabilities), and any
            // variant added later is one this build cannot resolve.
            _ => return false,
        }
    }
    affirmed
}

/// True iff `tenant` is within `scope`, ignoring row predicates (the
/// fail-closed own-tenant gate; see `constraint_admits_tenant`).
#[must_use]
pub fn scope_admits_tenant(scope: &AccessScope, tenant: Uuid) -> bool {
    if scope.is_unconstrained() {
        return true;
    }
    scope
        .constraints()
        .iter()
        .any(|c| constraint_admits_tenant(c, tenant))
}

/// The rows a scope admits for the caller's own tenant, as the decision's row
/// predicates (type UUID and/or `reference`) kept in their OR-of-ANDs
/// shape - "type A OR reference x" is not "type in {A} AND reference in {x}",
/// so the structure cannot be flattened into sets.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub enum RowClamp {
    /// No row narrowing: every row of the tenant.
    Any,
    /// Alternatives (OR), each a conjunction (AND) of row-property filters;
    /// empty = no row is admitted.
    Constraints(Vec<ScopeConstraint>),
}

impl RowClamp {
    /// Whether a row of `secret_type_uuid` and `reference` is admitted.
    ///
    /// Fail-closed: a filter of a kind or value type this build cannot
    /// evaluate does not match.
    #[must_use]
    pub fn admits(&self, secret_type_uuid: Uuid, reference: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Constraints(constraints) => constraints.iter().any(|c| {
                c.filters()
                    .iter()
                    .all(|f| filter_admits_row(f, secret_type_uuid, reference))
            }),
        }
    }

    /// True when no row is admitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Constraints(c) if c.is_empty())
    }

    /// Narrow by the caller's own `$filter type in (...)` set: an
    /// `In(secret_type, types)` filter is AND-ed into every alternative.
    #[must_use]
    pub fn restrict_to(self, types: Option<&[Uuid]>) -> Self {
        let Some(types) = types else {
            return self;
        };
        let type_filter = ScopeFilter::in_uuids(SECRET_TYPE_PROP, types.to_vec());
        match self {
            Self::Any => Self::Constraints(vec![ScopeConstraint::new(vec![type_filter])]),
            Self::Constraints(constraints) => Self::Constraints(
                constraints
                    .into_iter()
                    .map(|c| {
                        let mut filters = c.filters().to_vec();
                        filters.push(type_filter.clone());
                        ScopeConstraint::new(filters)
                    })
                    .collect(),
            ),
        }
    }

    /// The clamp as a row-only [`AccessScope`] for the repo's SQL queries
    /// (deny-all when empty).
    #[must_use]
    pub fn to_scope(&self) -> AccessScope {
        match self {
            Self::Any => AccessScope::allow_all(),
            Self::Constraints(c) if c.is_empty() => AccessScope::deny_all(),
            Self::Constraints(c) => AccessScope::from_constraints(c.clone()),
        }
    }
}

/// Whether one row-property filter admits the row. Only `Eq`/`In` on
/// [`SECRET_TYPE_PROP`] (UUID values) and [`REFERENCE_PROP`] (string values)
/// are evaluable; anything else fails closed.
fn filter_admits_row(filter: &ScopeFilter, secret_type_uuid: Uuid, reference: &str) -> bool {
    if !matches!(filter, ScopeFilter::Eq(_) | ScopeFilter::In(_)) {
        return false;
    }
    match filter.property() {
        SECRET_TYPE_PROP => filter
            .values()
            .iter()
            .any(|v| v.as_uuid() == Some(secret_type_uuid)),
        // Exact, case-sensitive string comparison; scopes are normalised to
        // string reference values (see [`normalize_reference_filters`]).
        REFERENCE_PROP => filter
            .values()
            .iter()
            .any(|v| matches!(v, ScopeValue::String(s) if s == reference)),
        _ => false,
    }
}

/// Derive the row clamp for `tenant` from a PDP scope: the alternatives, over
/// the constraints that admit the tenant, each reduced to its row-property
/// filters. A constraint without a row filter admits every row.
#[must_use]
pub fn row_clamp(scope: &AccessScope, tenant: Uuid) -> RowClamp {
    if scope.is_unconstrained() {
        return RowClamp::Any;
    }
    let mut alternatives = Vec::new();
    for constraint in scope
        .constraints()
        .iter()
        .filter(|c| constraint_admits_tenant(c, tenant))
    {
        let filters: Vec<ScopeFilter> = constraint
            .filters()
            .iter()
            .filter(|f| ROW_PROPS.contains(&f.property()))
            .map(normalize_reference_filter)
            .collect();
        match ScopeConstraint::try_new(filters) {
            Ok(c) => alternatives.push(c),
            Err(_) => return RowClamp::Any,
        }
    }
    RowClamp::Constraints(alternatives)
}

/// Intersection of two scopes (AND of two OR-of-ANDs): the cross product of
/// their constraints, each a conjunction of both sides' filters. Combines the
/// scopes of several actions into the one scope a lookup must satisfy.
#[must_use]
pub fn intersect_scopes(a: &AccessScope, b: &AccessScope) -> AccessScope {
    if a.is_unconstrained() {
        return b.clone();
    }
    if b.is_unconstrained() {
        return a.clone();
    }
    let mut constraints = Vec::new();
    for ca in a.constraints() {
        for cb in b.constraints() {
            let filters: Vec<ScopeFilter> =
                ca.filters().iter().chain(cb.filters()).cloned().collect();
            if let Ok(c) = ScopeConstraint::try_new(filters) {
                constraints.push(c);
            }
        }
    }
    AccessScope::from_constraints(constraints)
}

#[cfg(test)]
#[path = "authz_tests.rs"]
mod authz_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_that_matches_nothing_admits_no_tenant() {
        let dead_tenant = Uuid::from_u128(1);
        let live_tenant = Uuid::from_u128(2);
        // The empty set sits on a row property, which the tenant gate
        // otherwise ignores: the branch still matches nothing.
        let dead = ScopeConstraint::new(vec![
            ScopeFilter::eq(pep_properties::OWNER_TENANT_ID, dead_tenant),
            ScopeFilter::in_uuids(REFERENCE_PROP, vec![]),
        ]);
        let live = ScopeConstraint::new(vec![ScopeFilter::eq(
            pep_properties::OWNER_TENANT_ID,
            live_tenant,
        )]);

        let mixed = AccessScope::from_constraints(vec![dead.clone(), live]);
        assert!(!scope_admits_tenant(&mixed, dead_tenant));
        assert!(scope_admits_tenant(&mixed, live_tenant));

        let all_dead = AccessScope::from_constraints(vec![dead]);
        assert!(!scope_admits_tenant(&all_dead, dead_tenant));
    }
}

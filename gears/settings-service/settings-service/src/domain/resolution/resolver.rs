//! The Value Resolver: cache-first, then a dispatch on scope class.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use toolkit_macros::domain_model;

use serde_json::Value;
use settings_service_sdk::{EffectiveSource, SettingKey};
use toolkit_db::secure::DBRunner;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::cache::Generation;
use super::{
    EffectiveCache, EffectiveValue, OwnRow, ReaderRead, ScopeTarget, Subtree, TenantHierarchy,
    TrailEntry, scope_class, scope_path,
};
use crate::domain::access::{AccessRepository, EffectiveAccess, strictest};
use crate::domain::declaration::{Declaration, DeclarationRepository};
use crate::domain::error::DomainError;
use crate::domain::metric_labels::{ReadSource, ScopeClass};
use crate::domain::platform_scope::PlatformScope;
use crate::domain::validation::{TypeReader, TypeValidator};
use crate::domain::value::{StoredValue, ValueRepository};

/// The ancestry one read, or one batch, resolves against.
///
/// The chain is fetched at most once and only when a cascading declaration
/// needs it: a `global` or `local` setting never asks the tenant resolver.
#[domain_model]
pub struct Ancestry {
    root: Uuid,
    tenant: Uuid,
    chain: Option<Vec<Uuid>>,
}

impl Ancestry {
    /// For a target, given the root tenant.
    #[must_use]
    pub fn new(root: Uuid, target: ScopeTarget) -> Self {
        Self {
            root,
            tenant: target.tenant_id(root),
            chain: None,
        }
    }

    /// The requested tenant.
    #[must_use]
    pub fn tenant(&self) -> Uuid {
        self.tenant
    }

    /// The root tenant.
    #[must_use]
    pub fn root(&self) -> Uuid {
        self.root
    }

    /// The ancestor chain root to self, fetched on first use.
    async fn chain(&mut self, hierarchy: &dyn TenantHierarchy) -> Result<&[Uuid], DomainError> {
        if self.chain.is_none() {
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-6
            let chain = if self.tenant == self.root {
                vec![self.root]
            } else {
                hierarchy.chain(self.tenant).await?
            };
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-6
            self.chain = Some(chain);
        }
        Ok(self.chain.as_deref().unwrap_or(&[]))
    }
}

/// A value type's traits as a read serves them.
#[domain_model]
#[derive(Clone)]
struct ReadTraits {
    /// Always an object; empty for a type without traits and for one the
    /// registry does not hold.
    value: Value,
    /// Whether every caller would have been answered the same, so the value
    /// they are served with may be kept for all of them.
    shared: bool,
}

impl ReadTraits {
    /// Of a type this read was not shown. Another caller may be, so the value
    /// served with it is kept for nobody else.
    fn unknown() -> Self {
        Self {
            value: Value::Object(serde_json::Map::new()),
            shared: false,
        }
    }
}

/// A value type's traits read ahead of a change, for the read that follows its
/// commit ([`ValueResolver::prepare_traits`]).
#[domain_model]
pub struct PreparedTraits {
    value_type_id: String,
    traits: ReadTraits,
}

/// What one read, or one batch, shares across its keys: whom the value types
/// are read for, the ancestry, and the traits already read — a failure among
/// them, so a registry that does not answer is waited for once per type.
struct ReadRequest<'a> {
    /// `None` for a read that asks the registry nothing: it has what was
    /// prepared for it, and any other type degrades to no traits.
    reader: Option<TypeReader<'a>>,
    ancestry: Ancestry,
    traits: HashMap<String, Result<ReadTraits, DomainError>>,
}

impl<'a> ReadRequest<'a> {
    fn new(reader: TypeReader<'a>, root: Uuid, target: ScopeTarget) -> Self {
        Self {
            reader: Some(reader),
            ancestry: Ancestry::new(root, target),
            traits: HashMap::new(),
        }
    }

    fn prepared(prepared: PreparedTraits, root: Uuid, target: ScopeTarget) -> Self {
        Self {
            reader: None,
            ancestry: Ancestry::new(root, target),
            traits: HashMap::from([(prepared.value_type_id, Ok(prepared.traits))]),
        }
    }
}

/// What the dispatch produced, before traits and caching.
struct Walk {
    value: Value,
    source: EffectiveSource,
    source_tenant: Option<Uuid>,
    fallback: Value,
    fallback_source: EffectiveSource,
    fallback_tenant: Option<Uuid>,
    secret_backed: bool,
    trail: Vec<TrailEntry>,
    resolved_row_last_change_at: Option<time::OffsetDateTime>,
    own_row: Option<OwnRow>,
}

/// One descendant's value, as a walk over a subtree resolved it.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct SubtreeValue {
    /// The descendant.
    pub tenant_id: Uuid,
    /// Its scope path.
    pub scope: String,
    /// Its effective value; for a secret row the opaque handle token.
    pub value: Value,
    /// The tenant whose row supplies it; absent for the Schema Default.
    pub source_tenant: Option<Uuid>,
}

/// The resolver.
// @cpt-dod:cpt-cf-settings-service-dod-tenant-access-effective:p1
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-operations:p1
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-scope-class:p1
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-ancestry:p1
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-defaults:p1
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-fallthrough:p1
// @cpt-dod:cpt-cf-settings-service-dod-value-resolution-outcomes:p1
#[domain_model]
pub struct ValueResolver<D, V, A> {
    declarations: D,
    values: V,
    access: A,
    hierarchy: Arc<dyn TenantHierarchy>,
    platform: Arc<dyn PlatformScope>,
    validator: Arc<dyn TypeValidator>,
    cache: Arc<EffectiveCache>,
}

/// The value a row carries, in the form a reader may see.
///
/// A secret row yields its opaque handle token — the reference into the
/// Credential Store — never plaintext; the plaintext path is a separate,
/// per-setting authorized call.
fn value_of(row: &StoredValue) -> (Value, bool) {
    // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-10
    match (&row.value, &row.secret_ref) {
        (Some(value), _) => (value.clone(), false),
        (None, Some(secret_ref)) => (Value::String(secret_ref.clone()), true),
        (None, None) => (Value::Null, false),
    }
    // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-10
}

/// The row a walk serves among the scopes inspected, root to self: the
/// deepest one not flagged for review. A flagged row is skipped without being
/// served and without an error — the walk continues to the next nearest
/// scope, which for a cascading setting is the next ancestor and for the
/// others is nothing at all.
fn winner<'r>(inspected: &[Uuid], rows: &'r HashMap<Uuid, StoredValue>) -> Option<&'r StoredValue> {
    inspected
        .iter()
        .rev()
        .filter_map(|t| rows.get(t))
        .find(|row| !row.needs_review)
}

/// Pick the effective row among the scopes inspected and build the trail.
///
/// `inspected` is ordered root to self; the deepest valid override wins.
fn select(
    declaration: &Declaration,
    tenant: Uuid,
    root: Uuid,
    inspected: &[Uuid],
    rows: &HashMap<Uuid, StoredValue>,
) -> Walk {
    // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-8
    // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-1
    // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-2
    // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-3
    // Deepest first, a flagged row skipped: see `winner`.
    let winner = winner(inspected, rows);
    // @cpt-end:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-3
    // @cpt-end:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-2
    // @cpt-end:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-1
    // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-8

    // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-source-trail:p1:inst-vr-trail-4
    // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-source-trail:p1:inst-vr-trail-5
    // The trail is exactly the scopes inspected — the caller's own chain from
    // the root down — so a sibling or a descendant can never appear on it.
    let trail = inspected
        .iter()
        .map(|t| {
            let row = rows.get(t);
            TrailEntry {
                tenant_id: *t,
                scope: scope_path(*t, root),
                has_override: row.is_some(),
                provided_value: winner.is_some_and(|w| w.tenant_id == *t),
                needs_review: row.is_some_and(|r| r.needs_review),
                set_by: row.map(|r| r.set_by.clone()),
                set_by_tenant: row.and_then(|r| r.set_by_tenant),
                last_change_at: row.map(|r| r.last_change_at),
            }
        })
        .collect();
    // @cpt-end:cpt-cf-settings-service-flow-value-resolution-source-trail:p1:inst-vr-trail-5
    // @cpt-end:cpt-cf-settings-service-flow-value-resolution-source-trail:p1:inst-vr-trail-4

    // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-16
    // The fallback is the same walk with the requested scope's own row left
    // out: the deepest valid override above it, else the Schema Default. It is
    // what a revert would leave in effect, computed without deleting anything,
    // and it never reaches outside the chain the value itself came from — the
    // scopes it may name are exactly the ones `inspected` already holds.
    let fallback_row = inspected
        .iter()
        .rev()
        .filter(|t| **t != tenant)
        .filter_map(|t| rows.get(t))
        .find(|row| !row.needs_review);
    let (fallback, fallback_source, fallback_tenant) = match fallback_row {
        Some(row) => (
            value_of(row).0,
            EffectiveSource::Inherited,
            Some(row.tenant_id),
        ),
        None => (
            declaration.default_value.clone(),
            EffectiveSource::SchemaDefault,
            None,
        ),
    };
    // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-16

    // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-5
    // The flagged row stays where it is: excluded from the walk above, but
    // reported on the requested scope's own state so an administrator sees it.
    let own_row = rows.get(&tenant).map(|r| OwnRow {
        needs_review: r.needs_review,
        needs_review_detail: r.needs_review_detail.clone(),
        last_change_at: r.last_change_at,
        updated_at: r.updated_at,
    });
    // @cpt-end:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-5

    match winner {
        Some(row) => {
            let (value, secret_backed) = value_of(row);
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-9
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-10
            let source = if row.tenant_id == tenant {
                EffectiveSource::OwnOverride
            } else {
                EffectiveSource::Inherited
            };
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-10
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-9
            // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-source-trail:p1:inst-vr-trail-8
            // The value arm of the recency indicator is the resolved row's own
            // timestamp: within the caller's chain by construction, never a
            // maximum over scopes it could not read.
            let resolved_row_last_change_at = Some(row.last_change_at);
            // @cpt-end:cpt-cf-settings-service-flow-value-resolution-source-trail:p1:inst-vr-trail-8
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-6
            Walk {
                value,
                source,
                source_tenant: Some(row.tenant_id),
                fallback,
                fallback_source,
                fallback_tenant,
                secret_backed,
                trail,
                resolved_row_last_change_at,
                own_row,
            }
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-6
        }
        // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-4
        // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-11
        // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-14
        // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-4
        // Every path ends here when no valid override exists: the Schema
        // Default, which lives on the declaration and is independent of any
        // override ever set or cleared. The source says so; the value cannot,
        // because a type admitting `null` may have `null` as a set value.
        None => Walk {
            value: declaration.default_value.clone(),
            source: EffectiveSource::SchemaDefault,
            source_tenant: None,
            fallback,
            fallback_source,
            fallback_tenant,
            secret_backed: false,
            trail,
            resolved_row_last_change_at: None,
            own_row,
        },
        // @cpt-end:cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough:p1:inst-vr-nrf-4
        // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-14
        // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-11
        // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-4
    }
}

/// The effective value among `rows` found at the scopes `inspected` (root to
/// self) for a requested `tenant`: the winner the resolver would select, or
/// the Schema Default — the pure half of the in-transaction resolve.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveOver {
    /// The value; for a secret row the store reference, never plaintext.
    pub value: Value,
    /// Whether the value is a secret row's reference.
    pub secret_backed: bool,
    /// The tenant whose row supplies it; absent for the Schema Default.
    pub source_tenant: Option<Uuid>,
}

/// See [`EffectiveOver`].
#[must_use]
#[allow(
    clippy::implicit_hasher,
    reason = "the rows are the resolver's own index, built with the default hasher"
)]
pub fn effective_over(
    declaration: &Declaration,
    tenant: Uuid,
    root: Uuid,
    inspected: &[Uuid],
    rows: &HashMap<Uuid, StoredValue>,
) -> EffectiveOver {
    let walk = select(declaration, tenant, root, inspected, rows);
    EffectiveOver {
        value: walk.value,
        secret_backed: walk.secret_backed,
        source_tenant: walk.source_tenant,
    }
}

fn index(rows: Vec<StoredValue>) -> HashMap<Uuid, StoredValue> {
    rows.into_iter().map(|r| (r.tenant_id, r)).collect()
}

/// The effective value a walk produced, with the declaration's own facts.
///
/// # Errors
/// [`DomainError::Internal`] when the declaration carries an unknown scope
/// class; the walk refused one already, so this maps the same column once,
/// onto the constant the cache entry carries.
fn effective_value(
    declaration: &Declaration,
    root: Uuid,
    tenant: Uuid,
    walk: Walk,
    traits: Value,
) -> Result<EffectiveValue, DomainError> {
    let class =
        ScopeClass::parse(&declaration.scope_class).ok_or_else(|| DomainError::Internal {
            diagnostic: format!(
                "declaration `{}` carries the unknown scope class `{}`",
                declaration.key, declaration.scope_class
            ),
        })?;
    Ok(EffectiveValue {
        key: declaration.key.clone(),
        declaration_id: declaration.id,
        scope: scope_path(tenant, root),
        tenant_id: tenant,
        value: walk.value,
        source: walk.source,
        source_scope: walk.source_tenant.map(|t| scope_path(t, root)),
        fallback: walk.fallback,
        fallback_source: walk.fallback_source,
        fallback_scope: walk.fallback_tenant.map(|t| scope_path(t, root)),
        traits,
        trail: walk.trail,
        scope_class: class,
        data_classification: declaration.data_classification.clone(),
        domain_affinity: declaration.domain_affinity.clone(),
        secret_backed: walk.secret_backed,
        declaration_last_change_at: declaration.last_change_at,
        resolved_row_last_change_at: walk.resolved_row_last_change_at,
        own_row: walk.own_row,
    })
}

/// An assembled value, and whether it may be served to every caller.
struct Assembled {
    value: EffectiveValue,
    shared: bool,
}

/// One declaration's outcome in a batch.
type Outcome = Result<Arc<EffectiveValue>, DomainError>;

/// The scopes a read of a declaration inspects, root to self where it
/// inherits: the platform row alone for `global`, the target's chain for
/// `cascading`, the target's own row alone for `local`. One mapping for the
/// single read and the batch read, so the two cannot disagree.
fn inspected_tenants(
    declaration: &Declaration,
    root: Uuid,
    tenant: Uuid,
    chain: Option<&[Uuid]>,
) -> Result<Vec<Uuid>, DomainError> {
    match declaration.scope_class.as_str() {
        scope_class::GLOBAL => Ok(vec![root]),
        scope_class::CASCADING => {
            chain
                .map(<[Uuid]>::to_vec)
                .ok_or_else(|| DomainError::Internal {
                    diagnostic: format!(
                        "declaration `{}` is cascading and no ancestor chain was read",
                        declaration.key
                    ),
                })
        }
        scope_class::LOCAL => Ok(vec![tenant]),
        other => Err(DomainError::Internal {
            diagnostic: format!(
                "declaration `{}` carries the unknown scope class `{other}`",
                declaration.key
            ),
        }),
    }
}

/// The reader's report on a value: where it was answered from and the span
/// since `started`.
fn report(value: Arc<EffectiveValue>, hit: bool, started: Instant) -> ReaderRead {
    ReaderRead {
        value,
        source: if hit {
            ReadSource::Cache
        } else {
            ReadSource::Resolve
        },
        elapsed: started.elapsed(),
    }
}

fn same_detail(err: &DomainError) -> DomainError {
    match err {
        DomainError::Unavailable { detail } => DomainError::Unavailable {
            detail: detail.clone(),
        },
        // A refusal of the caller stays one on every item it reaches.
        DomainError::Unauthorized { resource } => DomainError::Unauthorized { resource },
        DomainError::Unauthenticated { dependency } => DomainError::Unauthenticated { dependency },
        DomainError::Internal { diagnostic } => DomainError::Internal {
            diagnostic: diagnostic.clone(),
        },
        other => DomainError::Internal {
            diagnostic: other.to_string(),
        },
    }
}

impl<D, V, A> ValueResolver<D, V, A>
where
    D: DeclarationRepository,
    V: ValueRepository,
    A: AccessRepository,
{
    /// Build the resolver over its repositories, ports and cache.
    pub fn new(
        declarations: D,
        values: V,
        access: A,
        hierarchy: Arc<dyn TenantHierarchy>,
        platform: Arc<dyn PlatformScope>,
        validator: Arc<dyn TypeValidator>,
        cache: Arc<EffectiveCache>,
    ) -> Self {
        Self {
            declarations,
            values,
            access,
            hierarchy,
            platform,
            validator,
            cache,
        }
    }

    /// A tenant's effective access for one declaration: the strictest row on
    /// its root-to-self chain, `overridable` when there is none.
    ///
    /// The chain is the same lookup the cascading walk uses, and it is walked
    /// for `local` and `global` settings too: they do not inherit their value,
    /// but their administrative access still narrows down the tree.
    ///
    /// # Errors
    /// [`DomainError`] when the chain or the rows cannot be read.
    pub async fn effective_access<C: DBRunner>(
        &self,
        conn: &C,
        declaration_id: Uuid,
        target: ScopeTarget,
    ) -> Result<EffectiveAccess, DomainError> {
        let mut by_declaration = self
            .effective_access_for(conn, &[declaration_id], target)
            .await?;
        Ok(by_declaration
            .remove(&declaration_id)
            .unwrap_or(EffectiveAccess::OVERRIDABLE))
    }

    /// Effective access of one tenant for several declarations, over one chain
    /// lookup and one set query.
    ///
    /// # Errors
    /// [`DomainError`] when the chain or the rows cannot be read.
    pub async fn effective_access_for<C: DBRunner>(
        &self,
        conn: &C,
        declaration_ids: &[Uuid],
        target: ScopeTarget,
    ) -> Result<HashMap<Uuid, EffectiveAccess>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-tenant-access-resolve:p1:inst-ta-resolve-1
        let root = self.platform.root_tenant().await?;
        let mut ancestry = Ancestry::new(root, target);
        let chain = ancestry.chain(self.hierarchy.as_ref()).await?.to_vec();
        // @cpt-end:cpt-cf-settings-service-algo-tenant-access-resolve:p1:inst-ta-resolve-1
        let rows = self
            .access
            .find_for_declarations(conn, &AccessScope::allow_all(), declaration_ids, &chain)
            .await?;
        let mut grouped: HashMap<Uuid, Vec<crate::domain::access::Restriction>> = HashMap::new();
        for row in rows {
            grouped.entry(row.declaration_id).or_default().push(row);
        }
        Ok(declaration_ids
            .iter()
            .map(|id| {
                let effective = grouped
                    .get(id)
                    .map_or(EffectiveAccess::OVERRIDABLE, |rows| strictest(rows));
                (*id, effective)
            })
            .collect())
    }

    /// The cache this resolver reads through.
    #[must_use]
    pub fn cache(&self) -> &Arc<EffectiveCache> {
        &self.cache
    }

    /// The hierarchy port, for callers that gate a target before resolving.
    #[must_use]
    pub fn hierarchy(&self) -> &Arc<dyn TenantHierarchy> {
        &self.hierarchy
    }

    /// The root tenant, whose id is platform scope.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the tenant resolver cannot answer.
    pub async fn root_tenant(&self) -> Result<Uuid, DomainError> {
        self.platform.root_tenant().await
    }

    /// Resolve one setting at a target, cache first.
    ///
    /// # Errors
    /// [`DomainError::NotFound`] when no declaration exists at the key;
    /// [`DomainError::Retired`] when it is retired; [`DomainError::Unavailable`]
    /// when a dependency of the walk cannot answer — never a substituted Schema
    /// Default, which lives in the same database and is equally unreachable.
    pub async fn resolve<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        key: &SettingKey,
        target: ScopeTarget,
    ) -> Result<Arc<EffectiveValue>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-1
        let root = self.platform.root_tenant().await?;
        let mut read = ReadRequest::new(reader, root, target);
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-1
        self.resolve_shared(conn, key, &mut read).await
    }

    /// Read ahead what a read of a setting of this value type will need of
    /// the types registry, so that [`Self::resolve_prepared`] needs nothing
    /// more of it.
    ///
    /// # Errors
    /// As the traits of [`Self::resolve`]: an outage of the registry or its
    /// refusal of the caller.
    pub async fn prepare_traits(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<PreparedTraits, DomainError> {
        Ok(PreparedTraits {
            value_type_id: value_type_id.to_owned(),
            traits: self.fetch_traits(reader, value_type_id).await?,
        })
    }

    /// [`Self::resolve`] with the traits already in hand, for the answer to a
    /// change that is committed: the types registry is not asked, so neither
    /// its outage nor its refusal is reported of a change that stands.
    ///
    /// # Errors
    /// As [`Self::resolve`], but for the registry's.
    pub async fn resolve_prepared<C: DBRunner>(
        &self,
        prepared: PreparedTraits,
        conn: &C,
        key: &SettingKey,
        target: ScopeTarget,
    ) -> Result<Arc<EffectiveValue>, DomainError> {
        let root = self.platform.root_tenant().await?;
        let mut read = ReadRequest::prepared(prepared, root, target);
        self.resolve_shared(conn, key, &mut read).await
    }

    /// [`Self::resolve`] for the reader boundary: the value with the report
    /// the reader records — the cache outcome and the span.
    ///
    /// The span starts at the cache lookup, after the root tenant is known,
    /// and ends at the outcome, so the chain walk falls inside it.
    ///
    /// # Errors
    /// As [`Self::resolve`], passed through unchanged.
    pub async fn resolve_for_reader<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        key: &SettingKey,
        target: ScopeTarget,
    ) -> Result<ReaderRead, DomainError> {
        let root = self.platform.root_tenant().await?;
        let mut read = ReadRequest::new(reader, root, target);
        let started = Instant::now();
        let (value, hit) = self.resolve_shared_traced(conn, key, &mut read).await?;
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-13
        Ok(report(value, hit, started))
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-13
    }

    /// [`Self::resolve_bulk`] for the reader boundary: one report per key that
    /// resolves. The one body of the bulk resolution; [`Self::resolve_bulk`]
    /// delegates here and drops the reports.
    ///
    /// The ancestry is shared and walked lazily, so the walk falls inside the
    /// span of the first key that needs it.
    ///
    /// # Errors
    /// As [`Self::resolve_bulk`].
    pub async fn resolve_bulk_for_reader<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        keys: &[SettingKey],
        target: ScopeTarget,
    ) -> Result<Vec<(SettingKey, Result<ReaderRead, DomainError>)>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-1
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-2
        // Without the root no key can be resolved: the batch's failure, not
        // each key's.
        let root = self.platform.root_tenant().await?;
        let mut read = ReadRequest::new(reader, root, target);
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-2
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-1
        let mut out = Vec::with_capacity(keys.len());
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-3
        for key in keys {
            let started = Instant::now();
            // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-4
            let outcome = self.resolve_shared_traced(conn, key, &mut read).await;
            // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-4
            // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-13
            let outcome = outcome.map(|(value, hit)| report(value, hit, started));
            // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-13
            // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-5
            out.push((key.clone(), outcome));
            // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-5
        }
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-3
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-6
        Ok(out)
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve-bulk:p1:inst-vr-bulk-6
    }

    /// Resolve several settings at one target, sharing one ancestry walk.
    ///
    /// One outcome per key: a key that fails leaves the others intact, and a
    /// key's failure never collapses the batch. Only what no key can be
    /// resolved without fails the whole of it.
    ///
    /// # Errors
    /// The platform scope's own failure, when the root tenant cannot be read.
    pub async fn resolve_bulk<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        keys: &[SettingKey],
        target: ScopeTarget,
    ) -> Result<Vec<(SettingKey, Result<Arc<EffectiveValue>, DomainError>)>, DomainError> {
        Ok(self
            .resolve_bulk_for_reader(reader, conn, keys, target)
            .await?
            .into_iter()
            .map(|(key, outcome)| (key, outcome.map(|read| read.value)))
            .collect())
    }

    /// Resolve declarations already loaded — a browse page — at one target,
    /// sharing one value read; one outcome per declaration.
    ///
    /// Cache first, per declaration; a retired one answers its own outcome.
    /// The chain is fetched only when a cascading declaration missed; what
    /// remains is read with a single query over the platform, the target and
    /// that chain, and each declaration then inspects the scopes its Scope
    /// Class names, as a single read of it does. A failed row read fails every
    /// miss; a failed chain fails the cascading ones alone. A page never lists
    /// one declaration twice, but if a batch does, each occurrence resolves.
    pub async fn resolve_declarations<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        declarations: &[Declaration],
        target: ScopeTarget,
    ) -> Vec<Result<Arc<EffectiveValue>, DomainError>> {
        let root = match self.platform.root_tenant().await {
            Ok(root) => root,
            Err(err) => {
                return declarations
                    .iter()
                    .map(|_| Err(same_detail(&err)))
                    .collect();
            }
        };
        let mut read = ReadRequest::new(reader, root, target);
        let tenant = read.ancestry.tenant;
        let mut out: Vec<Option<Outcome>> = Vec::with_capacity(declarations.len());
        // The misses, with the generation captured before their rows are read.
        let mut misses: Vec<(usize, Generation)> = Vec::new();
        for (position, declaration) in declarations.iter().enumerate() {
            if let Some(hit) = self.cache.get(&declaration.key, tenant) {
                out.push(Some(Ok(hit)));
                continue;
            }
            let seen = self.cache.generation(&declaration.key, tenant);
            if declaration.status.is_retired() {
                out.push(Some(Err(DomainError::Retired {
                    key: declaration.key.clone(),
                })));
                continue;
            }
            out.push(None);
            misses.push((position, seen));
        }
        if !misses.is_empty() {
            self.settle_misses(conn, declarations, &misses, &mut read, &mut out)
                .await;
        }
        out.into_iter()
            .map(|outcome| {
                outcome.unwrap_or_else(|| {
                    Err(DomainError::Internal {
                        diagnostic: "a browse declaration was left unresolved".to_owned(),
                    })
                })
            })
            .collect()
    }

    /// Fill the outcomes of the cache misses of a batch: the chain when a
    /// cascading one needs it, one read of every miss's rows, then each walk.
    async fn settle_misses<C: DBRunner>(
        &self,
        conn: &C,
        declarations: &[Declaration],
        misses: &[(usize, Generation)],
        read: &mut ReadRequest<'_>,
        out: &mut [Option<Outcome>],
    ) {
        let (root, tenant) = (read.ancestry.root, read.ancestry.tenant);
        let wants_chain = misses
            .iter()
            .any(|(position, _)| declarations[*position].scope_class == scope_class::CASCADING);
        let chain: Option<Result<Vec<Uuid>, DomainError>> = if wants_chain {
            Some(
                read.ancestry
                    .chain(self.hierarchy.as_ref())
                    .await
                    .map(<[Uuid]>::to_vec),
            )
        } else {
            None
        };
        // A chain that failed and nothing but cascading misses: no row read
        // could settle any of them.
        if let Some(Err(err)) = &chain {
            let only_cascading = misses
                .iter()
                .all(|(position, _)| declarations[*position].scope_class == scope_class::CASCADING);
            if only_cascading {
                for (position, _) in misses {
                    out[*position] = Some(Err(same_detail(err)));
                }
                return;
            }
        }
        // The platform, the target and, where it was read, the chain.
        let mut tenants = vec![root, tenant];
        if let Some(Ok(chain)) = &chain {
            tenants.extend(chain.iter().copied());
        }
        tenants.sort_unstable();
        tenants.dedup();
        let mut ids: Vec<Uuid> = misses
            .iter()
            .map(|(position, _)| declarations[*position].id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        // Unscoped, as `dispatch` reads them: inheritance crosses tenant
        // boundaries by design, and who may ask was decided at the door.
        let rows = match self
            .values
            .find_many_in_tenants(conn, &AccessScope::allow_all(), &ids, &tenants)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                for (position, _) in misses {
                    out[*position] = Some(Err(same_detail(&err)));
                }
                return;
            }
        };
        let mut grouped: HashMap<Uuid, Vec<StoredValue>> = HashMap::new();
        for row in rows {
            grouped.entry(row.declaration_id).or_default().push(row);
        }
        for (position, seen) in misses {
            let declaration = &declarations[*position];
            let chain_for_class = match &chain {
                Some(Ok(chain)) => Some(chain.as_slice()),
                _ => None,
            };
            let inspected = match (&chain, declaration.scope_class.as_str()) {
                (Some(Err(err)), scope_class::CASCADING) => Err(same_detail(err)),
                _ => inspected_tenants(declaration, root, tenant, chain_for_class),
            };
            let outcome = match inspected {
                Err(err) => Err(err),
                Ok(inspected) => {
                    let rows = index(
                        grouped
                            .get(&declaration.id)
                            .into_iter()
                            .flatten()
                            .filter(|row| inspected.contains(&row.tenant_id))
                            .cloned()
                            .collect(),
                    );
                    let walk = select(declaration, tenant, root, &inspected, &rows);
                    match self.traits(read, &declaration.value_type_id).await {
                        Err(err) => Err(err),
                        Ok(traits) => {
                            effective_value(declaration, root, tenant, walk, traits.value).map(
                                |effective| {
                                    let effective = Arc::new(effective);
                                    if traits.shared {
                                        self.cache.populate(Arc::clone(&effective), *seen);
                                    }
                                    effective
                                },
                            )
                        }
                    }
                }
            };
            out[*position] = Some(outcome);
        }
    }

    /// Resolve one setting at every descendant of a target in one pass — one
    /// key at many tenants, the axis the impact walk needs, where
    /// [`Self::resolve_bulk`] shares an ancestry across many keys at one.
    ///
    /// The target's chain is fetched once, the rows of the chain and of the
    /// whole subtree are read with one set query, and each descendant's chain
    /// is built in memory from the subtree's parent links: the tenant resolver
    /// and the database are each asked a fixed number of times, whatever the
    /// subtree holds. Each descendant is served under the same nearest-match
    /// and review fallthrough as a single read of it. The cache is neither
    /// read nor filled: a preview over thousands of scopes would only churn
    /// it, and what it answers is what the rows say now.
    ///
    /// # Errors
    /// [`DomainError::Retired`] for a retired declaration; [`DomainError::Unavailable`]
    /// when the tenant resolver or the database cannot answer.
    pub async fn resolve_subtree<C: DBRunner>(
        &self,
        conn: &C,
        declaration: &Declaration,
        target: ScopeTarget,
        subtree: &Subtree,
    ) -> Result<Vec<SubtreeValue>, DomainError> {
        if declaration.status.is_retired() {
            return Err(DomainError::Retired {
                key: declaration.key.clone(),
            });
        }
        let root = self.platform.root_tenant().await?;
        let mut ancestry = Ancestry::new(root, target);
        let target_tenant = ancestry.tenant();
        // The chain above the target, once; below it the links suffice.
        let chain = ancestry.chain(self.hierarchy.as_ref()).await?.to_vec();
        // Unscoped, as `dispatch` reads them: inheritance crosses tenant
        // boundaries by design, and who may ask was decided at the door.
        let mut ids = chain.clone();
        ids.extend(subtree.order.iter().copied());
        let rows = index(
            self.values
                .find_in_tenants(conn, &AccessScope::allow_all(), declaration.id, &ids)
                .await?,
        );
        let mut out = Vec::with_capacity(subtree.order.len());
        for descendant in &subtree.order {
            // The scopes a read of this descendant would inspect, by class:
            // the platform row alone, its own chain, or its own row alone.
            let inspected: Vec<Uuid> = match declaration.scope_class.as_str() {
                scope_class::GLOBAL => vec![root],
                scope_class::CASCADING => chain
                    .iter()
                    .copied()
                    .chain(
                        subtree
                            .path_from(target_tenant, *descendant)
                            .into_iter()
                            .skip(1),
                    )
                    .collect(),
                scope_class::LOCAL => vec![*descendant],
                other => {
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "declaration `{}` carries the unknown scope class `{other}`",
                            declaration.key
                        ),
                    });
                }
            };
            let (value, source_tenant) = match winner(&inspected, &rows) {
                Some(row) => (value_of(row).0, Some(row.tenant_id)),
                None => (declaration.default_value.clone(), None),
            };
            out.push(SubtreeValue {
                tenant_id: *descendant,
                scope: scope_path(*descendant, root),
                value,
                source_tenant,
            });
        }
        Ok(out)
    }

    /// The declaration at a key, whatever its status, or nothing.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn find_declaration<C: DBRunner>(
        &self,
        conn: &C,
        key: &SettingKey,
    ) -> Result<Option<Declaration>, DomainError> {
        self.declarations
            .find_by_key(conn, &AccessScope::allow_all(), key.as_str())
            .await
    }

    /// A tenant's root-to-self chain, as the access rules read it: the one
    /// tenant-resolver call a write makes, at its gate.
    ///
    /// # Errors
    /// [`DomainError`] when the chain cannot be read.
    pub async fn chain_of(&self, tenant: Uuid) -> Result<Vec<Uuid>, DomainError> {
        let root = self.platform.root_tenant().await?;
        let mut ancestry = Ancestry::new(root, ScopeTarget::Tenant(tenant));
        Ok(ancestry.chain(self.hierarchy.as_ref()).await?.to_vec())
    }

    /// Effective access for one declaration over a chain already resolved —
    /// database rows only, so a commit can derive it again under its lock
    /// without leaving the transaction.
    ///
    /// # Errors
    /// [`DomainError`] when the rows cannot be read.
    pub async fn access_on_chain<C: DBRunner>(
        &self,
        conn: &C,
        declaration_id: Uuid,
        chain: &[Uuid],
    ) -> Result<EffectiveAccess, DomainError> {
        let rows = self
            .access
            .find_in_tenants(conn, &AccessScope::allow_all(), declaration_id, chain)
            .await?;
        Ok(strictest(&rows))
    }

    /// The declaration by id, share-locked until the caller's transaction ends
    /// — what a write reads again before it stores, so a retire cannot slip in
    /// between the gate and the row.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn lock_declaration<C: DBRunner>(
        &self,
        conn: &C,
        id: Uuid,
    ) -> Result<Option<Declaration>, DomainError> {
        self.declarations
            .find_locked(conn, &AccessScope::allow_all(), id)
            .await
    }

    /// The declarations filed under a category — the bulk read's other selector.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn declarations_in_category<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        category_id: Uuid,
    ) -> Result<Vec<Declaration>, DomainError> {
        self.declarations
            .find_by_category(conn, scope, category_id)
            .await
    }

    /// A page of declarations for the administrative browse, under the
    /// caller's scope constraints and administrative-domain visibility, with
    /// the settings `hidden` for the caller — whose root-to-self chain is
    /// `hidden_for` — left out in the query, so the page comes back full. With
    /// `flagged_at`, only the settings whose own override at that tenant is
    /// flagged for review — narrowed in the same query.
    ///
    /// # Errors
    /// [`DomainError::Validation`] on an unmapped field or unsupported
    /// operator in the query; [`DomainError`] when the read fails.
    pub async fn list_declarations<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        hidden_for: &[Uuid],
        flagged_at: Option<Uuid>,
        query: &toolkit_odata::ODataQuery,
    ) -> Result<crate::domain::odata::Listing<Declaration>, DomainError> {
        let visible = crate::domain::category::visibility::domain_visibility(scope);
        self.declarations
            .list(conn, scope, &visible, hidden_for, flagged_at, query)
            .await
    }

    /// How many settings each of `category_ids` holds for the caller, split
    /// by mode and status — counted under exactly what [`Self::list_declarations`]
    /// pages: the caller's scope constraints, its administrative-domain
    /// visibility and the settings `hidden` for it, so a category's count
    /// agrees with the browse of it. A category with nothing to count is
    /// absent from the answer.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn tally_declarations<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        hidden_for: &[Uuid],
        category_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, crate::domain::declaration::CategoryTally>, DomainError> {
        let visible = crate::domain::category::visibility::domain_visibility(scope);
        self.declarations
            .tally_by_category(conn, scope, &visible, hidden_for, category_ids)
            .await
    }

    /// One candidate batch of the narrowed browse: [`Self::list_declarations`]
    /// with each candidate marked by whether its declaration text matched the
    /// needle, and its position in the listing.
    ///
    /// # Errors
    /// As [`Self::list_declarations`].
    pub async fn list_candidates<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        hidden_for: &[Uuid],
        flagged_at: Option<Uuid>,
        query: &toolkit_odata::ODataQuery,
        narrowing: &crate::domain::declaration::BrowseNarrowing<'_>,
    ) -> Result<toolkit_odata::Page<crate::domain::declaration::BrowseCandidate>, DomainError> {
        let visible = crate::domain::category::visibility::domain_visibility(scope);
        self.declarations
            .list_candidates(
                conn, scope, &visible, hidden_for, flagged_at, query, narrowing,
            )
            .await
    }

    /// Which of `keys` name a declaration the caller may see — the page's own
    /// three gates (grant, administrative domain, `hidden` on the caller's
    /// chain `hidden_for`), in one read.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn visible_keys<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        hidden_for: &[Uuid],
        keys: &[String],
    ) -> Result<Vec<String>, DomainError> {
        let visible = crate::domain::category::visibility::domain_visibility(scope);
        self.declarations
            .visible_keys(conn, scope, &visible, hidden_for, keys)
            .await
    }

    /// A page of the override rows flagged for review at the request's tenants
    /// — the review listing — in (declaration, tenant) order under a keyset
    /// cursor, the declarations' visibility, `hidden` exclusion, grant and
    /// selectors applied in the query.
    ///
    /// # Errors
    /// [`DomainError::Validation`] on a cursor that does not decode or was
    /// minted for another listing; [`DomainError`] when the read fails.
    pub async fn review_page<C: DBRunner>(
        &self,
        conn: &C,
        request: &crate::domain::value::ReviewRequest<'_>,
    ) -> Result<toolkit_odata::Page<StoredValue>, DomainError> {
        self.values.list_review(conn, request).await
    }

    /// The declarations with these ids, in one read — the rows of a page
    /// already passed the visibility predicates, so none is withheld here.
    ///
    /// # Errors
    /// [`DomainError`] when the read fails.
    pub async fn declarations_by_ids<C: DBRunner>(
        &self,
        conn: &C,
        ids: &[Uuid],
    ) -> Result<Vec<Declaration>, DomainError> {
        self.declarations
            .find_by_ids(conn, &AccessScope::allow_all(), ids)
            .await
    }

    /// Where a setting's value comes from at a target, with the trail.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    pub async fn effective_source<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        key: &SettingKey,
        target: ScopeTarget,
    ) -> Result<(EffectiveSource, Option<String>, Vec<TrailEntry>), DomainError> {
        let resolved = self.resolve(reader, conn, key, target).await?;
        Ok((
            resolved.source,
            resolved.source_scope.clone(),
            resolved.trail.clone(),
        ))
    }

    /// Resolve one setting at a target from the store, never from the cache
    /// and never into it: the freshness form of the read, outside any
    /// transaction. A consumer re-reading what a change notification named,
    /// a registration's read after its commit and the fallback a revert of a
    /// secret leaves in effect all ask it, so what they see is what the
    /// store holds at this moment, whatever this replica's cache still serves.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    pub async fn resolve_fresh<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        key: &SettingKey,
        target: ScopeTarget,
    ) -> Result<Arc<EffectiveValue>, DomainError> {
        self.resolve_fresh_for_reader(reader, conn, key, target)
            .await
            .map(|read| read.value)
    }

    /// [`Self::resolve_fresh`] for the reader boundary: the value with the
    /// report the reader records. The cache is never asked, so the report's
    /// source is always the resolve; the span starts once the root tenant is
    /// known, as the ordinary read's does.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    pub async fn resolve_fresh_for_reader<C: DBRunner>(
        &self,
        reader: TypeReader<'_>,
        conn: &C,
        key: &SettingKey,
        target: ScopeTarget,
    ) -> Result<ReaderRead, DomainError> {
        let root = self.platform.root_tenant().await?;
        let mut read = ReadRequest::new(reader, root, target);
        let started = Instant::now();
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-fresh-read:p1:inst-ca-fresh-2
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-fresh-read:p1:inst-ca-fresh-3
        // No `EffectiveCache` is consulted: the declaration and the rows are
        // read from the store over the requested tenant's chain.
        let declaration = self.declaration(conn, key).await?;
        let assembled = self.assemble(conn, &declaration, &mut read).await?;
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-fresh-read:p1:inst-ca-fresh-3
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-fresh-read:p1:inst-ca-fresh-2
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-fresh-read:p1:inst-ca-fresh-4
        // Never stored: the result goes to the caller and nowhere else, so the
        // read leaves the cache as it found it.
        Ok(report(Arc::new(assembled.value), false, started))
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-fresh-read:p1:inst-ca-fresh-4
    }

    /// The rows an effective value at `tenant` is selected from, read through
    /// the caller's transaction over a chain it already holds: the in-transaction
    /// form of the resolve. It bypasses the cache and never populates it, and
    /// asks no resolver — `chain` is `tenant`'s root-to-self chain, handed in,
    /// and is read only for a `cascading` setting. Returns the scopes the value
    /// is selected among, root to self, with the rows found there.
    ///
    /// # Errors
    /// [`DomainError`] when the rows cannot be read.
    pub async fn rows_over<C: DBRunner>(
        &self,
        conn: &C,
        declaration: &Declaration,
        tenant: Uuid,
        root: Uuid,
        chain: &[Uuid],
    ) -> Result<(Vec<Uuid>, HashMap<Uuid, StoredValue>), DomainError> {
        let scope = AccessScope::allow_all();
        match declaration.scope_class.as_str() {
            scope_class::GLOBAL => {
                let row = self
                    .values
                    .find_one(conn, &scope, declaration.id, root)
                    .await?;
                Ok((vec![root], index(row.into_iter().collect())))
            }
            scope_class::CASCADING => {
                let rows = self
                    .values
                    .find_in_tenants(conn, &scope, declaration.id, chain)
                    .await?;
                Ok((chain.to_vec(), index(rows)))
            }
            scope_class::LOCAL => {
                let row = self
                    .values
                    .find_one(conn, &scope, declaration.id, tenant)
                    .await?;
                Ok((vec![tenant], index(row.into_iter().collect())))
            }
            other => Err(DomainError::Internal {
                diagnostic: format!(
                    "declaration `{}` carries the unknown scope class `{other}`",
                    declaration.key
                ),
            }),
        }
    }

    async fn resolve_shared<C: DBRunner>(
        &self,
        conn: &C,
        key: &SettingKey,
        read: &mut ReadRequest<'_>,
    ) -> Result<Arc<EffectiveValue>, DomainError> {
        self.resolve_shared_traced(conn, key, read)
            .await
            .map(|(value, _)| value)
    }

    /// [`Self::resolve_shared`] that also says whether the cache answered —
    /// at the first lookup or again after the declaration load.
    async fn resolve_shared_traced<C: DBRunner>(
        &self,
        conn: &C,
        key: &SettingKey,
        read: &mut ReadRequest<'_>,
    ) -> Result<(Arc<EffectiveValue>, bool), DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-2
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-3
        if let Some(hit) = self.cache.get(key.as_str(), read.ancestry.tenant) {
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-cache-read:p1:inst-vr-cache-5
            return Ok((hit, true));
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-cache-read:p1:inst-vr-cache-5
        }
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-3
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-2
        // Captured the moment the cache came up empty, before the first
        // database read: the store at the end is refused if an invalidation
        // of the key or the scope lands in between, since what this read
        // brings back may predate the write that evicted the slot.
        let seen = self.cache.generation(key.as_str(), read.ancestry.tenant);
        let declaration = self.declaration(conn, key).await?;
        self.resolve_loaded(conn, &declaration, read, Some(seen))
            .await
    }

    /// The declaration behind a key, or the outcome that stands in for it.
    async fn declaration<C: DBRunner>(
        &self,
        conn: &C,
        key: &SettingKey,
    ) -> Result<Declaration, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-4
        // Declarations carry no tenant column and runtime configuration is not
        // an administrative read: the walk sees every declaration, and the
        // administrative surface applies its own visibility before calling.
        let found = self
            .declarations
            .find_by_key(conn, &AccessScope::allow_all(), key.as_str())
            .await?;
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-4
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-5
        // No row is all the service observes. Whether the owning gear has yet
        // to register or the key never existed is the consumer's to settle
        // from its own boot ordering; nothing here guesses.
        let Some(declaration) = found else {
            return Err(DomainError::NotFound {
                resource: "declaration",
            });
        };
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-5
        Ok(declaration)
    }

    /// The value with whether the cache answered. `seen` is the generation
    /// the caller captured on its own cache miss; a caller that loaded the
    /// declaration some other way captures it here, on this miss, which is the
    /// earliest point it has.
    async fn resolve_loaded<C: DBRunner>(
        &self,
        conn: &C,
        declaration: &Declaration,
        read: &mut ReadRequest<'_>,
        seen: Option<Generation>,
    ) -> Result<(Arc<EffectiveValue>, bool), DomainError> {
        if let Some(hit) = self.cache.get(&declaration.key, read.ancestry.tenant) {
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-cache-read:p1:inst-vr-cache-5
            return Ok((hit, true));
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-cache-read:p1:inst-vr-cache-5
        }
        let seen = seen.unwrap_or_else(|| {
            self.cache
                .generation(&declaration.key, read.ancestry.tenant)
        });
        let assembled = self.assemble(conn, declaration, read).await?;
        let effective = Arc::new(assembled.value);
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-11
        if assembled.shared {
            self.cache.populate(Arc::clone(&effective), seen);
        }
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-11
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-12
        // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-cache-read:p1:inst-vr-cache-5
        Ok((effective, false))
        // @cpt-end:cpt-cf-settings-service-algo-value-resolution-cache-read:p1:inst-vr-cache-5
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-12
    }

    /// The walk, assembled into a value: everything a resolve does but the
    /// cache's two touches. The cached form and the freshness form share it.
    async fn assemble<C: DBRunner>(
        &self,
        conn: &C,
        declaration: &Declaration,
        read: &mut ReadRequest<'_>,
    ) -> Result<Assembled, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-6
        // A positive fact, distinct from not-found; the retained values stay
        // in the table and are not returned.
        if declaration.status.is_retired() {
            return Err(DomainError::Retired {
                key: declaration.key.clone(),
            });
        }
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-6
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-7
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-8
        // A failing dependency propagates as it is. The Schema Default is not
        // substituted: it lives in the same database as the rows the walk
        // could not read, and a value served from a half-answered walk would
        // be a guess dressed as a resolution.
        let walk = self.dispatch(conn, declaration, &mut read.ancestry).await?;
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-8
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-7
        // @cpt-begin:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-9
        let traits = self.traits(read, &declaration.value_type_id).await?;
        // @cpt-end:cpt-cf-settings-service-flow-value-resolution-resolve:p1:inst-vr-resolve-9
        let value = effective_value(
            declaration,
            read.ancestry.root,
            read.ancestry.tenant,
            walk,
            traits.value,
        )?;
        Ok(Assembled {
            value,
            shared: traits.shared,
        })
    }

    /// The value type's trait set, for rendering, read once per type of a
    /// request.
    async fn traits(
        &self,
        read: &mut ReadRequest<'_>,
        value_type_id: &str,
    ) -> Result<ReadTraits, DomainError> {
        if !read.traits.contains_key(value_type_id) {
            let fetched = match read.reader {
                Some(reader) => self.fetch_traits(reader, value_type_id).await,
                None => Ok(ReadTraits::unknown()),
            };
            read.traits.insert(value_type_id.to_owned(), fetched);
        }
        match &read.traits[value_type_id] {
            Ok(traits) => Ok(traits.clone()),
            Err(err) => Err(same_detail(err)),
        }
    }

    /// The value type's trait set as the registry has it now.
    ///
    /// A type the registry no longer knows degrades to an empty set rather
    /// than failing the read: the value still resolves, only its rendering
    /// metadata is gone. An unreachable registry is unavailability, as for any
    /// dependency of the walk, and its refusal of the caller stays a refusal.
    async fn fetch_traits(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<ReadTraits, DomainError> {
        match self.validator.resolve_traits(reader, value_type_id).await {
            // A type without traits carries `null`; the result always carries
            // an object, so a client renders it without a special case.
            Ok(traits) => Ok(ReadTraits {
                value: if traits.raw.is_object() {
                    traits.raw
                } else {
                    Value::Object(serde_json::Map::new())
                },
                shared: !traits.tenant_owned,
            }),
            Err(DomainError::Validation { .. }) => Ok(ReadTraits::unknown()),
            Err(other) => Err(other),
        }
    }

    /// Scope-class resolution dispatch: a total dispatch over the three
    /// classes, each ending in the Schema Default.
    async fn dispatch<C: DBRunner>(
        &self,
        conn: &C,
        declaration: &Declaration,
        ancestry: &mut Ancestry,
    ) -> Result<Walk, DomainError> {
        // Inheritance crosses tenant boundaries by design — the walk reads an
        // ancestor's rows on the requested tenant's behalf — so the rows are
        // read unscoped here. Who may ask is decided at the door, by the
        // administrative surface's authorization or by the in-process trust
        // boundary, never by narrowing which rows the walk may see.
        let scope = AccessScope::allow_all();
        let (root, tenant) = (ancestry.root, ancestry.tenant);
        // The scopes this class inspects, from the one mapping the batch read
        // shares; an unknown class is refused here, before any read. Only a
        // cascading setting asks for the ancestry.
        let chain = if declaration.scope_class == scope_class::CASCADING {
            Some(ancestry.chain(self.hierarchy.as_ref()).await?.to_vec())
        } else {
            None
        };
        let inspected = inspected_tenants(declaration, root, tenant, chain.as_deref())?;
        match declaration.scope_class.as_str() {
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-1
            scope_class::GLOBAL => {
                // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-2
                let row = self
                    .values
                    .find_one(conn, &scope, declaration.id, inspected[0])
                    .await?;
                // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-2
                // A tenant asking for a global setting is served the platform
                // value read-only: the platform row is never its own override.
                // Gating that on the tenant's effective access arrives with
                // tenant access restrictions; today every setting is visible.
                let rows = index(row.into_iter().collect());
                Ok(select(declaration, tenant, root, &inspected, &rows))
            }
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-1
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-5
            scope_class::CASCADING => {
                // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-7
                // One exact-match set query over the ancestor ids. The chain
                // begins at the root, so platform scope is its first element
                // and needs no disjunct; the scope column is compared as an id
                // and never scanned as a path.
                let rows = self
                    .values
                    .find_in_tenants(conn, &scope, declaration.id, &inspected)
                    .await?;
                // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-7
                Ok(select(declaration, tenant, root, &inspected, &index(rows)))
            }
            // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-5
            // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-12
            // Local, the only class left once `inspected` accepted the rest.
            _ => {
                // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-13
                // The requested tenant's row and nothing else: a local setting
                // is never inherited, so no ancestor is asked for.
                let row = self
                    .values
                    .find_one(conn, &scope, declaration.id, inspected[0])
                    .await?;
                // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-13
                let rows = index(row.into_iter().collect());
                Ok(select(declaration, tenant, root, &inspected, &rows))
            } // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-12
        }
        // @cpt-begin:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-15
        // Each arm returns the resolved value with its source and source scope.
        // @cpt-end:cpt-cf-settings-service-algo-value-resolution-dispatch:p1:inst-vr-disp-15
    }
}

#[cfg(test)]
#[path = "resolver_tests.rs"]
mod resolver_tests;

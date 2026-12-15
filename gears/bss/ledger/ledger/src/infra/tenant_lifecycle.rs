//! Tenant lifecycle — the platform-registry anchor for the gear's all-tenants
//! background sweeps.
//!
//! **Why this exists.** The ledger's own tables are the wrong source of truth
//! for "which tenants exist". Ledger data is append-only and is never cleaned,
//! so once a tenant has posted a single `journal_entry` it stays in every
//! ledger-derived tenant enumeration **forever** — after it is soft-deleted,
//! and after it is hard-deleted from `public.tenants` outright. A sweep that
//! enumerates from ledger data and then appends one row per tenant per tick
//! feeds itself: it enumerates from a table that never shrinks and writes into
//! another table that never shrinks. That is precisely how
//! `bss.ledger_reconciliation_run` reached 29 GB / 61M rows on stage1, with
//! ~99.9% of the rows belonging to tenants that no longer exist (68%
//! soft-deleted, 28% absent from the registry entirely).
//!
//! This module re-anchors those sweeps on the **platform tenant registry**
//! (the `tenant-resolver` gear). A candidate set derived from ledger data is
//! classified against the registry, and [`plan_lifecycle`] turns the answer
//! into what to reconcile and what may be reclaimed.
//!
//! **Positive evidence only for deletes.** The resolver contract answers
//! unknown ids by omission, and which ids a plugin knows is deployment-shaped:
//! the AM-backed plugin reads `public.tenants`, but `static-tr-plugin` knows
//! only its configured list and `single-tenant-tr-plugin` only its one
//! configured tenant. An omission is therefore NOT proof of deletion. So:
//!
//! * `Active` / `Suspended` → **live**, reconciled. A suspended tenant still
//!   owns real money — its open period must still tie out, and it can be
//!   unsuspended.
//! * `Deleted` → **deleted**, not reconciled, and its uneventful runs may be
//!   reclaimed. `Deleted` is terminal in AM (every lifecycle transition out of
//!   it is rejected), so the tenant will never post again.
//! * omitted → **unregistered**, not reconciled when
//!   `recon.unregistered_tenants` is `skip` (the default: with an
//!   authoritative registry this is the hard-deleted case), but **never**
//!   purged.
//! * the registry recognised **none** of a non-empty candidate set → the
//!   answer is treated as unavailable (the same as a failed read): a scoped or
//!   misbound plugin answers that way, and reading it literally would stop
//!   reconciling the whole fleet.

use std::collections::HashMap;
use std::fmt;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetTenantsRequest, HubTenantResolver, TenantId, TenantResolverApi, TenantStatus,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::config::UnregisteredTenants;

/// Tenant ids per registry lookup. The AM-backed registry resolves a batch with
/// one `WHERE id IN (…)` — one bind parameter per id — so the batch must stay
/// well under Postgres' 65,535-parameter ceiling, and within the contract's
/// `MAX_GET_TENANTS_IDS`. A fleet with more tenants than this is split across
/// several round trips rather than failing at the driver.
const LOOKUP_CHUNK: usize = 500;

/// What the platform registry says about one tenant it knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryLifecycle {
    /// `Active` or `Suspended` — still owns a live ledger; keep sweeping it.
    Live,
    /// Soft-deleted (`Deleted`) — terminal; never posts again.
    Deleted,
}

impl From<TenantStatus> for RegistryLifecycle {
    fn from(status: TenantStatus) -> Self {
        match status {
            TenantStatus::Deleted => Self::Deleted,
            // Active or Suspended; a status this build does not know is live
            // too: only a positive `Deleted` may make a tenant purgeable.
            _ => Self::Live,
        }
    }
}

/// Narrow port: classify a ledger-derived candidate set against the platform
/// tenant registry.
///
/// Adapting the registry behind a one-method port keeps the background sweeps
/// unit-testable without faking the whole `TenantResolverApi` surface (the
/// same shape [`crate::infra::seller_guard::TenantTypeReader`] uses for AM's
/// tenant-type read).
#[async_trait]
pub trait TenantLifecycleReader: Send + Sync {
    /// The registry lifecycle of every candidate the registry knows, in any
    /// status. Ids the registry does not know are absent from the map.
    ///
    /// # Errors
    /// [`NoRegistry`] when no registry is registered at all, [`Unreachable`]
    /// when it has never answered and is unavailable; otherwise the registry read failed (transport /
    /// storage fault). Callers treat either as "lifecycle unknown" — see
    /// [`plan_lifecycle`].
    async fn lifecycles(
        &self,
        candidates: &[Uuid],
    ) -> anyhow::Result<HashMap<Uuid, RegistryLifecycle>>;
}

/// No tenant registry is registered in the process at all — as opposed to one
/// that is registered and fails. Returned (inside `anyhow`) by
/// [`TenantLifecycleReader::lifecycles`]; [`plan_lifecycle`] turns it into
/// [`LifecycleUnavailable::NotRegistered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no tenant registry (TenantResolverApi) is registered")]
pub struct NoRegistry;

/// The registry is registered but has never answered, and answers
/// `ServiceUnavailable`: what a directory-resolved client returns while no
/// resolver is reachable. A registry that has answered once and then fails is
/// a failed read instead. [`plan_lifecycle`] turns it into
/// [`LifecycleUnavailable::Unreachable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the tenant registry (TenantResolverApi) is unreachable")]
pub struct Unreachable;

/// Where [`ResolverTenantLifecycleReader`] takes the resolver from.
enum Source {
    /// A resolver that is always there.
    Fixed(Arc<dyn TenantResolverApi>),
    /// The one registered in the gear's hub at the time of the read, if any.
    Hub(HubTenantResolver),
}

/// [`TenantLifecycleReader`] backed by the platform [`TenantResolverApi`].
pub struct ResolverTenantLifecycleReader {
    source: Source,
    /// The registry has answered at least once: from then on, its
    /// unavailability is a transient failure, not an absent provider.
    answered: AtomicBool,
}

impl ResolverTenantLifecycleReader {
    /// Build the reader over a resolver that is always there.
    #[must_use]
    pub fn new(resolver: Arc<dyn TenantResolverApi>) -> Self {
        Self {
            source: Source::Fixed(resolver),
            answered: AtomicBool::new(false),
        }
    }

    /// Build the reader over the resolver registered in the gear's hub, looked
    /// up on each read: while none is registered a read fails with
    /// [`NoRegistry`], and a resolver registered later is found.
    #[must_use]
    pub fn over_hub(resolver: HubTenantResolver) -> Self {
        Self {
            source: Source::Hub(resolver),
            answered: AtomicBool::new(false),
        }
    }

    fn resolver(&self) -> Result<Arc<dyn TenantResolverApi>, NoRegistry> {
        match &self.source {
            Source::Fixed(resolver) => Ok(Arc::clone(resolver)),
            // `resolver()` fails only when nothing is registered (or the hub
            // is gone); a registered resolver's failures come from its calls.
            // Calls then go through the checked adapter, never the raw
            // client: an answer about tenants not asked for is refused.
            Source::Hub(hub) => {
                hub.resolver().map_err(|_| NoRegistry)?;
                Ok(Arc::new(hub.clone()))
            }
        }
    }
}

#[async_trait]
impl TenantLifecycleReader for ResolverTenantLifecycleReader {
    async fn lifecycles(
        &self,
        candidates: &[Uuid],
    ) -> anyhow::Result<HashMap<Uuid, RegistryLifecycle>> {
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }
        // Background sweep: the registry is read on the platform plane, with
        // no caller identity. A plugin that knows only part of the fleet
        // recognises none of a foreign candidate set, which `plan_lifecycle`
        // treats as "unavailable" rather than "everyone is gone".
        let resolver = self.resolver()?;
        let mut known = HashMap::with_capacity(candidates.len());
        for chunk in candidates.chunks(LOOKUP_CHUNK) {
            let ids: Vec<TenantId> = chunk.iter().copied().map(TenantId).collect();
            let asked = ids.len();
            // Every status (no filter): `Deleted` must come back as `Deleted`,
            // so that only a positive answer — never an omission — makes a
            // tenant purgeable.
            let found = resolver
                .get_tenants(
                    PlatformSecurityContext::outbound_marker(),
                    GetTenantsRequest::new(ids),
                )
                .await
                .map_err(|e| {
                    // Unavailable before it ever answered: no provider has come
                    // (a directory client while no resolver is reachable). Once
                    // it has answered -- in an earlier read or an earlier chunk
                    // of this one -- the same error is a transient failed read.
                    if matches!(e, CanonicalError::ServiceUnavailable { .. })
                        && !self.answered.load(Ordering::Relaxed)
                    {
                        anyhow::Error::new(Unreachable)
                    } else {
                        anyhow::anyhow!("tenant registry lookup ({asked} candidates): {e}")
                    }
                })?;
            self.answered.store(true, Ordering::Relaxed);
            // Only the chunk's own tenants: a foreign answer must neither make
            // `known` non-empty nor overwrite an earlier chunk's lifecycle.
            if let Some(foreign) = found.tenants.iter().find(|t| !chunk.contains(&t.id.0)) {
                anyhow::bail!(
                    "tenant registry answered for tenant {} it was not asked about",
                    foreign.id
                );
            }
            known.extend(
                found
                    .tenants
                    .into_iter()
                    .map(|t| (t.id.0, RegistryLifecycle::from(t.status))),
            );
        }
        Ok(known)
    }
}

/// How a sweep treats its candidate set this tick.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LifecyclePlan {
    /// Tenants to sweep: live ones, plus unregistered ones under
    /// [`UnregisteredTenants::Reconcile`].
    pub reconcile: Vec<Uuid>,
    /// Tenants the registry reports soft-deleted: skipped, and the only ones
    /// whose uneventful runs may be reclaimed.
    pub deleted: Vec<Uuid>,
    /// Tenants the registry did not return, skipped under
    /// [`UnregisteredTenants::Skip`]. Never purged — an omission is not proof.
    pub unregistered: Vec<Uuid>,
}

impl LifecyclePlan {
    /// The fail-safe plan: sweep every candidate, skip and reclaim nothing.
    #[must_use]
    pub fn reconcile_all(candidates: &[Uuid]) -> Self {
        Self {
            reconcile: candidates.to_vec(),
            ..Self::default()
        }
    }
}

/// Why the registry's answer could not be used this tick.
#[derive(Debug)]
pub enum LifecycleUnavailable {
    /// No registry is registered at all ([`NoRegistry`]). Unlike a failed read
    /// this is not a transient fault to cover by reconciling everything: with
    /// no registry ever, that would reconcile the whole history every tick.
    NotRegistered,
    /// The registry has never answered and cannot ([`Unreachable`]). Skipped
    /// like [`Self::NotRegistered`]: a consumer of a remote resolver always has
    /// a client, so a resolver that never comes looks like this, every tick.
    Unreachable,
    /// The registry read itself failed.
    ReadFailed(anyhow::Error),
    /// The read succeeded but recognised none of a non-empty candidate set —
    /// what a misbound plugin, or one serving only other tenants, returns, not a plausible fleet.
    NoneRecognised {
        /// Size of the candidate set the registry was asked about.
        candidates: usize,
    },
}

impl LifecycleUnavailable {
    /// Stable metric label for the reason.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NotRegistered => "not_registered",
            Self::Unreachable => "unreachable",
            Self::ReadFailed(_) => "read_failed",
            Self::NoneRecognised { .. } => "none_recognised",
        }
    }
}

impl fmt::Display for LifecycleUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegistered => write!(f, "{NoRegistry}"),
            Self::Unreachable => write!(f, "{Unreachable}"),
            Self::ReadFailed(e) => write!(f, "tenant-registry read failed: {e}"),
            Self::NoneRecognised { candidates } => write!(
                f,
                "tenant registry recognised none of {candidates} candidates \
                 (misbound resolver plugin or wrong tenant source?)"
            ),
        }
    }
}

/// Turn the registry's answer about `candidates` into this tick's plan.
///
/// # Errors
/// [`LifecycleUnavailable`] when the answer cannot be trusted — no registry is
/// registered, the read failed, or it recognised none of a non-empty candidate
/// set. The caller then skips the tick ([`LifecycleUnavailable::NotRegistered`],
/// [`LifecycleUnavailable::Unreachable`]) or falls back to
/// [`LifecyclePlan::reconcile_all`] (the others).
pub fn plan_lifecycle<S: BuildHasher>(
    candidates: &[Uuid],
    answer: anyhow::Result<HashMap<Uuid, RegistryLifecycle, S>>,
    unregistered: UnregisteredTenants,
) -> Result<LifecyclePlan, LifecycleUnavailable> {
    let known = answer.map_err(|e| {
        if e.is::<NoRegistry>() {
            LifecycleUnavailable::NotRegistered
        } else if e.is::<Unreachable>() {
            LifecycleUnavailable::Unreachable
        } else {
            LifecycleUnavailable::ReadFailed(e)
        }
    })?;
    if known.is_empty() && !candidates.is_empty() {
        return Err(LifecycleUnavailable::NoneRecognised {
            candidates: candidates.len(),
        });
    }
    let mut plan = LifecyclePlan::default();
    for &tenant in candidates {
        match known.get(&tenant) {
            Some(RegistryLifecycle::Deleted) => plan.deleted.push(tenant),
            None if unregistered == UnregisteredTenants::Skip => plan.unregistered.push(tenant),
            Some(RegistryLifecycle::Live) | None => plan.reconcile.push(tenant),
        }
    }
    Ok(plan)
}

#[cfg(test)]
#[path = "tenant_lifecycle_tests.rs"]
mod tests;

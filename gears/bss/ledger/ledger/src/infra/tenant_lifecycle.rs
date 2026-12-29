//! [`plan_lifecycle`] checks ledger sweep candidates against the platform tenant
//! registry. The append-only journal retains every tenant that ever posted, even after
//! deletion. Reconciling all of them every tick grew `bss.ledger_reconciliation_run` on
//! stage1 to 29 GB (61M rows). About 99.9% of rows were for defunct tenants
//! (68% soft-deleted, 28% absent from the registry).
//!
//! Only explicit deletion permits purging. AM reads `public.tenants`, while the static
//! and single-tenant plugins know only configured tenants. A missing id can therefore
//! mean the plugin has limited coverage.
//!
//! * Reconcile `Active` and `Suspended` tenants. Suspended tenants retain balances and
//!   can resume activity.
//! * Skip `Deleted` tenants and reclaim only uneventful runs. Deletion is terminal in AM.
//! * Never purge omitted tenants. `recon.unregistered_tenants` controls whether to
//!   reconcile them (default `skip`).
//! * Treat zero matches for non-empty input as a failed read. A misconfigured plugin
//!   could otherwise halt reconciliation for the whole fleet.

use std::collections::HashMap;
use std::fmt;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tenant_resolver_sdk::{GetTenantsRequest, PlatformTenantResolverApi, TenantId, TenantStatus};
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::config::UnregisteredTenants;

/// AM binds one parameter per id. Keep batches within `MAX_GET_TENANTS_IDS` and well
/// below the `PostgreSQL` limit of 65,535 parameters.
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
            // Treat unknown statuses as live. Only an explicit `Deleted` permits purging.
            _ => Self::Live,
        }
    }
}

/// Classify sweep candidates without requiring tests to implement the full
/// [`PlatformTenantResolverApi`].
#[async_trait]
pub trait TenantLifecycleReader: Send + Sync {
    /// Return all known candidates regardless of status. Omit unknown ids.
    ///
    /// # Errors
    ///
    /// [`NoRegistry`] if no client is registered, [`Unreachable`] for
    /// `ServiceUnavailable` before the first success, or the underlying read error. See
    /// [`plan_lifecycle`].
    async fn lifecycles(
        &self,
        candidates: &[Uuid],
    ) -> anyhow::Result<HashMap<Uuid, RegistryLifecycle>>;
}

/// No registry client in the hub. [`plan_lifecycle`] maps this to
/// [`LifecycleUnavailable::NotRegistered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no tenant registry (PlatformTenantResolverApi) is registered")]
pub struct NoRegistry;

/// The client returned `ServiceUnavailable` before its first success. [`plan_lifecycle`]
/// maps this to [`LifecycleUnavailable::Unreachable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the tenant registry (PlatformTenantResolverApi) is unreachable")]
pub struct Unreachable;

/// [`TenantLifecycleReader`] backed by the platform [`PlatformTenantResolverApi`].
pub struct ResolverTenantLifecycleReader {
    hub: Arc<ClientHub>,
    /// After the first success, treat outages as transient read failures.
    answered: AtomicBool,
}

impl ResolverTenantLifecycleReader {
    /// Look up the resolver on every read so late registrations take effect.
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            hub: Arc::clone(hub),
            answered: AtomicBool::new(false),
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
        // Background sweeps read as the platform. Only a missing client yields
        // `NoRegistry`.
        let resolver = self
            .hub
            .try_get::<dyn PlatformTenantResolverApi>()
            .ok_or(NoRegistry)?;
        let mut known = HashMap::with_capacity(candidates.len());
        for chunk in candidates.chunks(LOOKUP_CHUNK) {
            let ids: Vec<TenantId> = chunk.iter().copied().map(TenantId).collect();
            let asked = ids.len();
            // Request all statuses so the registry can explicitly confirm deletion.
            let found = resolver
                .get_tenants(
                    PlatformSecurityContext::outbound_marker(),
                    GetTenantsRequest::new(ids),
                )
                .await
                .map_err(|e| {
                    // Even one successful chunk makes a later outage transient.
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
    /// No client in the hub ([`NoRegistry`]). Skip the tick to avoid reconciling the
    /// entire history indefinitely.
    NotRegistered,
    /// A directory client may exist before a resolver is reachable ([`Unreachable`]).
    /// Skip the tick as for [`Self::NotRegistered`].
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

/// Plan this tick from the registry response.
///
/// # Errors
///
/// Skip the tick for [`LifecycleUnavailable::NotRegistered`] or
/// [`LifecycleUnavailable::Unreachable`]. Other read failures and zero matches for
/// non-empty input require [`LifecyclePlan::reconcile_all`].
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

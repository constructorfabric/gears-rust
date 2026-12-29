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

use anyhow::Context as _;
use async_trait::async_trait;
use futures::StreamExt;
use tenant_resolver_sdk::{
    GetTenantsRequest, PlatformTenantResolverApi, PlatformTenantResolverApiExt, TenantId,
    TenantStatus,
};
use toolkit::ClientHub;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::config::UnregisteredTenants;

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
    /// If no client is registered or a read fails. Never an empty answer instead: that
    /// would say the registry knows none of the candidates.
    async fn lifecycles(
        &self,
        candidates: &[Uuid],
    ) -> anyhow::Result<HashMap<Uuid, RegistryLifecycle>>;
}

/// [`TenantLifecycleReader`] backed by the platform [`PlatformTenantResolverApi`].
pub struct ResolverTenantLifecycleReader {
    hub: Arc<ClientHub>,
}

impl ResolverTenantLifecycleReader {
    /// Look up the resolver on every read so late registrations take effect.
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            hub: Arc::clone(hub),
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
        // Background sweeps read as the platform.
        let resolver = self
            .hub
            .try_get::<dyn PlatformTenantResolverApi>()
            .context("no tenant registry (PlatformTenantResolverApi) is registered")?;
        // Request every status so the registry can explicitly confirm deletion.
        let ids = candidates.iter().copied().map(TenantId).collect::<Vec<_>>();
        let mut batches = resolver.get_many_tenants(
            PlatformSecurityContext::outbound_marker(),
            GetTenantsRequest::new(ids),
        );
        let mut known = HashMap::with_capacity(candidates.len());
        while let Some(batch) = batches.next().await {
            let tenants = batch.context("tenant registry lookup")?;
            known.extend(
                tenants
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
    /// The registry read itself failed, or no registry is registered.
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
            Self::ReadFailed(_) => "read_failed",
            Self::NoneRecognised { .. } => "none_recognised",
        }
    }
}

impl fmt::Display for LifecycleUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // With its causes: the outermost context alone does not tell an outage from
            // a registry that is not there.
            Self::ReadFailed(e) => write!(f, "tenant-registry read failed: {e:#}"),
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
/// A failed read and zero matches for non-empty input, which both require
/// [`LifecyclePlan::reconcile_all`].
pub fn plan_lifecycle<S: BuildHasher>(
    candidates: &[Uuid],
    answer: anyhow::Result<HashMap<Uuid, RegistryLifecycle, S>>,
    unregistered: UnregisteredTenants,
) -> Result<LifecyclePlan, LifecycleUnavailable> {
    let known = answer.map_err(LifecycleUnavailable::ReadFailed)?;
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

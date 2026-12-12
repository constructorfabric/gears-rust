//! Production [`MembershipGuardDispatcher`]: discovers the registered
//! membership guards and asks each to admit a change.
//!
//! Discovery is [`types_registry_sdk::list_plugin_instances`] followed by
//! [`types_registry_sdk::plugin_client`] for each instance, as in
//! Account Management's principal-lifecycle dispatcher: every `PluginV1<MembershipGuardSpecV1>` instance in the types registry is
//! a guard, and each is reached through the scoped `ClientHub` client
//! registered under its instance id. There is no vendor selection.
//!
//! Guards are resolved on every check, never cached, so the relative init
//! order of RG and the guards' gears is irrelevant: a snapshot taken at RG's
//! init could miss a guard whose gear starts later, and a missing guard is
//! an unchecked grant. The listing is a platform read (types-registry SPEC
//! §8.4): which gears guard RG is a process-wide fact, not something the
//! caller is entitled to see or narrow.
//!
//! Failure policy is fail-closed. Anything that stops a guard from deciding
//! (registry down or slow, no scoped client yet, guard timeout) is
//! unavailable (503); a malformed instance is an internal error (500).
//! The first refusal, in instance-id order, ends the check.
//!
//! Expected guards. The registry listing is mutable — any platform-plane
//! writer can delete an instance — so it cannot be the only record of which
//! guards must be consulted. The dispatcher starts from the guards that the
//! gears of this process published through `gts_publication(...)`
//! ([`toolkit::GearCtx::admitted_plugin_instance_ids`], seeded by RG's `init`
//! with [`RegistryMembershipGuardDispatcher::expecting`]): the runtime admits
//! those before any application `init`, and the set is fixed by the binary
//! and its configuration. Every guard listed later joins the set too, even
//! on a check that fails. An
//! expected guard missing from the listing makes every check unavailable
//! (503, logged at `warn`) instead of admitting the change without it, so
//! retiring a guard on purpose takes an RG restart with its gear removed.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use resource_group_sdk::{
    MembershipChange, MembershipGuardError, MembershipGuardSpecV1, MembershipGuardV1,
};
use toolkit::ClientHub;
use toolkit::plugins::{ContainedFailure, call_contained};
use toolkit_security::SecurityContext;
use types_registry_sdk::{
    GtsInstanceId, PlatformTypesRegistryApi, PluginDiscoveryError, list_plugin_instances,
    plugin_client,
};

use crate::domain::error::DomainError;
use crate::domain::membership_guard::MembershipGuardDispatcher;

/// Budget for the registry listing that discovers the guards.
pub(crate) const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Budget for one guard's decision on one change. A guard that needs longer
/// is cancelled and the change fails as unavailable (retryable).
pub(crate) const GUARD_TIMEOUT: Duration = Duration::from_secs(10);

/// Discovers guards through the types registry and `ClientHub`. See the
/// module docs.
pub struct RegistryMembershipGuardDispatcher {
    hub: Arc<ClientHub>,
    registry: Arc<dyn PlatformTypesRegistryApi>,
    /// Instance ids of every guard expected so far. Only grows: a guard that
    /// disappears from the listing is a guard that must still be consulted.
    expected: Mutex<HashSet<GtsInstanceId>>,
}

impl RegistryMembershipGuardDispatcher {
    #[must_use]
    pub fn new(hub: Arc<ClientHub>, registry: Arc<dyn PlatformTypesRegistryApi>) -> Self {
        Self {
            hub,
            registry,
            expected: Mutex::new(HashSet::new()),
        }
    }

    /// Treat the guard instances `ids` as expected from the first check on,
    /// before any listing has shown them. RG's `init` passes the instances its
    /// process published (see the module docs).
    #[must_use]
    pub fn expecting(self, ids: impl IntoIterator<Item = GtsInstanceId>) -> Self {
        self.expected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(ids);
        self
    }

    /// Every registered guard, in instance-id order so the outcome is
    /// deterministic. Fails rather than skipping a guard it cannot reach: a
    /// silently skipped guard is an unchecked grant.
    ///
    /// The listing is checked against the expected guards, and recorded,
    /// before any guard is resolved, so a guard seen only during a check that
    /// then fails on another guard still has to be consulted once the failure
    /// clears.
    async fn resolve(&self) -> Result<Guards, DomainError> {
        let instances = list_plugin_instances::<MembershipGuardSpecV1>(
            self.registry.as_ref(),
            DISCOVERY_TIMEOUT,
        )
        .await
        .map_err(discovery_error)?;
        let listed: Vec<GtsInstanceId> = instances
            .iter()
            .map(|instance| instance.id.clone())
            .collect();
        self.ensure_expected_guards_listed(&listed)?;
        instances
            .iter()
            .map(|instance| {
                plugin_client::<MembershipGuardSpecV1, dyn MembershipGuardV1>(&self.hub, instance)
                    .map(|guard| (instance.id.clone(), guard))
            })
            .collect::<Result<_, _>>()
            .map_err(discovery_error)
    }

    /// Remember every guard listed now, then fail closed when an expected
    /// guard — published by this process, or listed on an earlier check — is
    /// missing from this listing. The lock is held only for set operations,
    /// never across an await.
    fn ensure_expected_guards_listed(&self, listed: &[GtsInstanceId]) -> Result<(), DomainError> {
        let mut expected = self.expected.lock().unwrap_or_else(PoisonError::into_inner);
        // Sorted, so the log line and the error name them in a stable order.
        let mut missing: Vec<&str> = expected
            .iter()
            .filter(|id| !listed.contains(id))
            .map(AsRef::as_ref)
            .collect();
        missing.sort_unstable();
        let missing: Vec<String> = missing.into_iter().map(str::to_owned).collect();
        // Remember every guard listed now even when this check fails: a guard
        // seen only during an outage of another must still be expected once
        // the other returns.
        expected.extend(listed.iter().cloned());
        if !missing.is_empty() {
            tracing::warn!(
                ?missing,
                "expected membership guards are no longer registered; refusing membership \
                 changes until they return or resource-group restarts"
            );
            return Err(unavailable(format!(
                "membership guard(s) no longer registered: {}",
                missing.join(", ")
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl MembershipGuardDispatcher for RegistryMembershipGuardDispatcher {
    async fn check(
        &self,
        ctx: &SecurityContext,
        change: &MembershipChange,
    ) -> Result<(), DomainError> {
        let guards = self.resolve().await?;
        for (gts_id, guard) in guards {
            match consult(guard, ctx, change).await {
                Ok(()) => {
                    tracing::debug!(
                        change = change.kind(),
                        guard = %gts_id,
                        "membership guard admitted the change"
                    );
                }
                Err(Verdict::Refused { reason, detail }) => {
                    // `MembershipChange` is non-exhaustive: a kind added
                    // later still gets logged, just without these ids.
                    let (tenant_id, group_id) = match change {
                        MembershipChange::Add {
                            tenant_id,
                            group_id,
                            ..
                        } => (Some(*tenant_id), Some(*group_id)),
                        _ => (None, None),
                    };
                    tracing::warn!(
                        change = change.kind(),
                        guard = %gts_id,
                        ?group_id,
                        ?tenant_id,
                        %reason,
                        %detail,
                        "membership guard refused the change"
                    );
                    return Err(DomainError::membership_refused(reason, detail));
                }
                Err(Verdict::Unavailable(detail)) => {
                    tracing::warn!(
                        change = change.kind(),
                        guard = %gts_id,
                        %detail,
                        "membership guard could not decide"
                    );
                    return Err(unavailable(format!("guard {gts_id}: {detail}")));
                }
                Err(Verdict::Broken) => {
                    tracing::error!(
                        change = change.kind(),
                        guard = %gts_id,
                        "membership guard panicked"
                    );
                    return Err(DomainError::InternalError);
                }
            }
        }
        Ok(())
    }
}

enum Verdict {
    Refused { reason: String, detail: String },
    Unavailable(String),
    Broken,
}

/// Run one guard inline under [`GUARD_TIMEOUT`]. The future is polled here
/// rather than spawned, so it never outlives the check: on timeout or when
/// the caller goes away it is dropped. A panicking guard is contained.
async fn consult(
    guard: Arc<dyn MembershipGuardV1>,
    ctx: &SecurityContext,
    change: &MembershipChange,
) -> Result<(), Verdict> {
    match call_contained(GUARD_TIMEOUT, guard.check(ctx, change)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(MembershipGuardError::Refused { reason, detail })) => {
            Err(Verdict::Refused { reason, detail })
        }
        Ok(Err(MembershipGuardError::Unavailable { detail })) => Err(Verdict::Unavailable(detail)),
        // `MembershipGuardError` is non-exhaustive: a kind this build does
        // not know cannot be read as an admission.
        Ok(Err(other)) => Err(Verdict::Unavailable(other.to_string())),
        Err(ContainedFailure::Panicked) => Err(Verdict::Broken),
        Err(ContainedFailure::Elapsed) => Err(Verdict::Unavailable(format!(
            "no answer within {GUARD_TIMEOUT:?}; cancelled"
        ))),
    }
}

/// Every registered guard with its instance id, in instance-id order.
type Guards = Vec<(GtsInstanceId, Arc<dyn MembershipGuardV1>)>;

/// A discovery failure as RG's error: unavailable (503) when time can fix it,
/// internal (500) for a broken guard instance.
fn discovery_error(err: PluginDiscoveryError) -> DomainError {
    match err {
        PluginDiscoveryError::Unavailable(detail) => unavailable(detail),
        PluginDiscoveryError::Malformed(detail) => {
            tracing::error!(%detail, "membership guard instance is malformed");
            DomainError::InternalError
        }
    }
}

fn unavailable(message: String) -> DomainError {
    DomainError::ServiceUnavailable {
        message,
        retry_after_seconds: None,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "membership_guard_tests.rs"]
mod membership_guard_tests;

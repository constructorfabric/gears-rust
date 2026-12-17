//! Resource-ownership check trait used by `delete_tenant`.
//!
//! AM has to reject soft-delete while the tenant still owns something
//! (DESIGN §3.5). AM holds a trait-object slot so the production wiring
//! can plug in the configured answer without threading a third generic
//! parameter through `TenantService<R, P>`:
//!
//! * [`crate::infra::rg::RgResourceOwnershipChecker`] — whether the tenant
//!   owns a resource group whose type blocks tenant deletion;
//! * then [`crate::infra::tenant_lifecycle::TenantLifecycleDispatcher`] —
//!   every tenant-lifecycle hook other gears register;
//!
//! asked in that order through [`AllOwnershipCheckers`].
//!
//! [`InertResourceOwnershipChecker`] (never reports a blocker) is kept for
//! unit tests only.
//!
//! The check takes no `SecurityContext`: the answer to "does tenant T own
//! anything?" must not depend on who is deleting T. A caller-scoped check
//! lets a caller who cannot see a tenant's resources delete the tenant
//! from under them, and refuses a caller who can. The tenant-level
//! `DELETE` authorization has already run when the check is asked, and the
//! check discloses nothing beyond a count.

use async_trait::async_trait;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::error::DomainError;

/// Contract for finding what `tenant_id` still owns. A reported blocker
/// rejects soft-delete with [`DomainError::TenantHasResources`], whose
/// violation shows the blocker's description to the deleting caller.
///
/// Implementations MUST answer from a caller-independent view (see the
/// module docs), and the description MUST say only what kind of thing
/// blocks the delete, never which one: the caller passed the tenant's
/// `DELETE` authorization, which does not imply read access to what the
/// tenant owns.
#[async_trait]
pub trait ResourceOwnershipChecker: Send + Sync {
    /// Returns a description of the kind of thing `tenant_id` still owns
    /// that blocks its soft-delete, or `None` when nothing does. One blocker
    /// is enough; there may be more. Any I/O failure MUST be funnelled through
    /// [`DomainError`] so the service layer can surface it through the
    /// normal error taxonomy.
    async fn find_blocker(&self, tenant_id: Uuid) -> Result<Option<String>, DomainError>;
}

/// No-op checker — never reports a blocker. Reserved for unit
/// tests; not bound in production, where the gear entry-point always wires
/// either the resource-group checker or the configured plugin.
#[domain_model]
#[derive(Debug, Default, Clone)]
pub struct InertResourceOwnershipChecker;

#[async_trait]
impl ResourceOwnershipChecker for InertResourceOwnershipChecker {
    async fn find_blocker(&self, _tenant_id: Uuid) -> Result<Option<String>, DomainError> {
        Ok(None)
    }
}

/// Asks every checker in order and reports the first blocker: the tenant may
/// be deleted only when none of them reports one. A checker that fails stops
/// the check with its error, so an unanswered question never reads as "owns
/// nothing".
#[domain_model]
pub struct AllOwnershipCheckers {
    checkers: Vec<std::sync::Arc<dyn ResourceOwnershipChecker>>,
}

impl AllOwnershipCheckers {
    /// Combine `checkers`, asked in the order given.
    #[must_use]
    pub fn new(checkers: Vec<std::sync::Arc<dyn ResourceOwnershipChecker>>) -> Self {
        Self { checkers }
    }
}

#[async_trait]
impl ResourceOwnershipChecker for AllOwnershipCheckers {
    async fn find_blocker(&self, tenant_id: Uuid) -> Result<Option<String>, DomainError> {
        for checker in &self.checkers {
            if let Some(blocker) = checker.find_blocker(tenant_id).await? {
                return Ok(Some(blocker));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers as scripted and counts the questions it was asked.
    struct Scripted {
        answer: Result<Option<&'static str>, ()>,
        asked: AtomicUsize,
    }

    impl Scripted {
        fn new(answer: Result<Option<&'static str>, ()>) -> Arc<Self> {
            Arc::new(Self {
                answer,
                asked: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl ResourceOwnershipChecker for Scripted {
        async fn find_blocker(&self, _tenant_id: Uuid) -> Result<Option<String>, DomainError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            match self.answer {
                Ok(blocker) => Ok(blocker.map(str::to_owned)),
                Err(()) => Err(DomainError::service_unavailable("down")),
            }
        }
    }

    /// No blocker from any checker: the tenant may go, and every checker was asked.
    #[tokio::test]
    async fn all_checkers_reports_nothing_when_none_blocks() {
        let (first, second) = (Scripted::new(Ok(None)), Scripted::new(Ok(None)));
        let all = AllOwnershipCheckers::new(vec![first.clone(), second.clone()]);
        assert_eq!(
            all.find_blocker(Uuid::from_u128(1)).await.expect("ok"),
            None
        );
        assert_eq!(first.asked.load(Ordering::SeqCst), 1);
        assert_eq!(second.asked.load(Ordering::SeqCst), 1);
    }

    /// The first blocker is reported and the checkers after it are not asked.
    #[tokio::test]
    async fn all_checkers_reports_the_first_blocker() {
        let first = Scripted::new(Ok(None));
        let second = Scripted::new(Ok(Some("a live resource remains")));
        let third = Scripted::new(Ok(Some("never asked")));
        let all = AllOwnershipCheckers::new(vec![first, second, third.clone()]);
        assert_eq!(
            all.find_blocker(Uuid::from_u128(1))
                .await
                .expect("ok")
                .as_deref(),
            Some("a live resource remains")
        );
        assert_eq!(third.asked.load(Ordering::SeqCst), 0);
    }

    /// A failing checker fails the check, even when a later one would pass.
    #[tokio::test]
    async fn all_checkers_fails_when_a_checker_fails() {
        let all = AllOwnershipCheckers::new(vec![Scripted::new(Err(())), Scripted::new(Ok(None))]);
        assert!(matches!(
            all.find_blocker(Uuid::from_u128(1)).await,
            Err(DomainError::ServiceUnavailable { .. })
        ));
    }

    #[tokio::test]
    async fn inert_checker_never_reports_a_blocker() {
        let c = InertResourceOwnershipChecker;
        assert_eq!(
            c.find_blocker(Uuid::from_u128(0x1)).await.expect("ok"),
            None
        );
    }
}

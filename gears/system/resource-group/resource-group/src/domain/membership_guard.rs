//! Port through which `MembershipService` asks other gears to admit a
//! membership change. See [`resource_group_sdk::membership_guard`] for the
//! contract guards implement; the production dispatcher lives in
//! `infra::membership_guard`.

use async_trait::async_trait;
use resource_group_sdk::MembershipChange;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use crate::domain::error::DomainError;

/// Consults every registered membership guard about one change.
#[async_trait]
pub trait MembershipGuardDispatcher: Send + Sync {
    /// Admit (`Ok`) or veto a change. A refusal is
    /// [`DomainError::MembershipRefused`]; a guard that cannot decide is
    /// [`DomainError::ServiceUnavailable`]; a broken registration is
    /// [`DomainError::InternalError`].
    async fn check(
        &self,
        ctx: &SecurityContext,
        change: &MembershipChange,
    ) -> Result<(), DomainError>;
}

/// Admits every change without consulting anyone. For tests and for
/// compositions with no guard support.
#[domain_model]
#[derive(Debug, Clone, Copy, Default)]
pub struct AdmitAllMembershipGuards;

#[async_trait]
impl MembershipGuardDispatcher for AdmitAllMembershipGuards {
    async fn check(
        &self,
        _ctx: &SecurityContext,
        _change: &MembershipChange,
    ) -> Result<(), DomainError> {
        Ok(())
    }
}

//! Roles that people get through a user group: who decides about them, and
//! whether this deployment uses them at all.
//!
//! A role can be assigned to a group, and then adding a member hands the role
//! out. AM knows nothing about roles, so it asks the grant authority, another
//! gear. [`GrantAuthority`] is that question as the services see it.
//!
//! A deployment without such assignments runs in [`GrantMode::Disabled`], and
//! nobody is asked. A wrong mode would hand out roles without a check, so the
//! mode is not only configuration. The database keeps the mode that the
//! deployment last accepted, and [`settle_mode`] compares both at startup.
//!
//! Contract: `docs/user-groups/features/feature-direct-membership.md`.

use std::fmt;

use async_trait::async_trait;
use serde::Deserialize;
use thiserror::Error;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;

/// Whether roles can be assigned to user groups in this deployment. Every
/// replica and every gear that assigns roles must agree on it.
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantMode {
    /// They can. The grant authority must allow every new member.
    Required,
    /// They cannot. New members need no permission of a grant authority.
    #[default]
    Disabled,
}

impl GrantMode {
    /// The `SMALLINT` encoding of the `user_group_grant_mode.mode` column.
    #[must_use]
    pub const fn as_smallint(self) -> i16 {
        match self {
            Self::Disabled => 0,
            Self::Required => 1,
        }
    }

    /// Decode `user_group_grant_mode.mode`. `None` for a value outside `{0, 1}`.
    #[must_use]
    pub const fn from_smallint(value: i16) -> Option<Self> {
        match value {
            0 => Some(Self::Disabled),
            1 => Some(Self::Required),
            _ => None,
        }
    }
}

impl fmt::Display for GrantMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Required => "required",
            Self::Disabled => "disabled",
        })
    }
}

/// Decides about the roles of user groups. No database connection may be held
/// during a call.
#[async_trait]
pub trait GrantAuthority: Send + Sync {
    /// The mode of this process.
    fn mode(&self) -> GrantMode;

    /// Allow the caller in `ctx` to add the user to the group, which hands out
    /// every role of the group. Only `Ok` is a permission.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupGrantRefused`] when the caller may not hand
    ///   out one of the roles.
    /// * [`DomainError::ServiceUnavailable`] when there is no answer.
    async fn admit_addition(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError>;

    /// Whether the group has a role assignment, or a reservation for one, that
    /// must go before the group can be deleted.
    ///
    /// # Errors
    ///
    /// [`DomainError::ServiceUnavailable`] when there is no complete answer.
    async fn blocks_deletion(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError>;
}

/// The guard of the grant authority, asked directly and in either mode.
#[async_trait]
pub trait AssignmentCheck: Send + Sync {
    /// As [`GrantAuthority::blocks_deletion`], but [`GrantMode::Disabled`] does
    /// not answer in place of the guard.
    ///
    /// # Errors
    ///
    /// [`DomainError::ServiceUnavailable`] when there is no complete answer.
    async fn has_assignment(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError>;
}

/// A user group and its tenant.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupRef {
    pub tenant_id: Uuid,
    pub group_id: Uuid,
}

/// The mode that the deployment last accepted, in the database.
#[async_trait]
pub trait GrantModeRepo: Send + Sync {
    /// The stored mode. `None` before the first start.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn load(&self) -> Result<Option<GrantMode>, DomainError>;

    /// Store the first mode. If another process has stored one in the meantime,
    /// it stays. Returns the mode that is stored now.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn store_first(&self, mode: GrantMode) -> Result<GrantMode, DomainError>;

    /// Change the stored mode if it still is `from`. `false` when it is not.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn change(&self, from: GrantMode, to: GrantMode) -> Result<bool, DomainError>;

    /// One page of the user groups of all tenants in any state, in the order of
    /// their ids. `after` is the last group of the page before. An empty page
    /// is the end.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn groups_after(&self, after: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError>;
}

/// Why the configured mode was not accepted.
#[domain_model]
#[derive(Debug, Error)]
pub enum GrantModeError {
    /// Only a guard can tell that no assignment is left, and there is none to
    /// ask.
    #[error(
        "the stored grant mode is `required`, and the change to `disabled` needs the grant guard: \
         {reason}"
    )]
    NoGuard { reason: String },
    #[error(
        "the stored grant mode is `required` and cannot change to `disabled`: user group \
         {group_id} of tenant {tenant_id} still has a role assignment or a reservation"
    )]
    AssignmentLeft { tenant_id: Uuid, group_id: Uuid },
    #[error(
        "the stored grant mode is `required` and cannot change to `disabled`: the grant guard \
         gave no answer about user group {group_id} of tenant {tenant_id}"
    )]
    NoAnswer {
        tenant_id: Uuid,
        group_id: Uuid,
        #[source]
        cause: Box<DomainError>,
    },
    /// Another process stored a mode at the same moment, and it is not the one
    /// that this process is configured with.
    #[error("another process stored another grant mode at the same moment; start again")]
    Overtaken,
    #[error("the stored grant mode cannot be read or written: {0}")]
    Store(#[from] DomainError),
}

/// Compare the configured mode with the stored one, and store the change if it
/// is allowed.
///
/// * The first start stores the configured mode.
/// * `disabled` can become `required` at any time.
/// * `required` becomes `disabled` only after `guard` has said for every group
///   of every tenant that it has no assignment. Without that check the roles of
///   a group would go to new members without a permission.
///
/// The stored mode changes only if it still is the one that was read. A process
/// that loses this race reads the mode again and goes on if it is the
/// configured one, so that replicas with one configuration can start together.
/// That is safe for `disabled` too, because each process has finished its own
/// check before it tries to store the change.
///
/// `guard` is the one to ask, or the reason why there is none.
///
/// A new assignment or a new group during the check would go unnoticed. That is
/// why the mode changes in a restart of all replicas while nothing writes.
///
/// # Errors
///
/// [`GrantModeError`]. The process must not start then.
pub async fn settle_mode(
    configured: GrantMode,
    modes: &dyn GrantModeRepo,
    guard: Result<&dyn AssignmentCheck, String>,
) -> Result<(), GrantModeError> {
    let Some(stored) = modes.load().await? else {
        let stored = modes.store_first(configured).await?;
        // Replicas of a new installation may all be the first.
        return if stored == configured {
            Ok(())
        } else {
            Err(GrantModeError::Overtaken)
        };
    };
    match (stored, configured) {
        (GrantMode::Required, GrantMode::Required) | (GrantMode::Disabled, GrantMode::Disabled) => {
            return Ok(());
        }
        (GrantMode::Disabled, GrantMode::Required) => {}
        (GrantMode::Required, GrantMode::Disabled) => {
            let guard = guard.map_err(|reason| GrantModeError::NoGuard { reason })?;
            demand_no_assignment(modes, guard).await?;
        }
    }
    if !modes.change(stored, configured).await? {
        return if modes.load().await? == Some(configured) {
            Ok(())
        } else {
            Err(GrantModeError::Overtaken)
        };
    }
    tracing::info!(from = %stored, to = %configured, "user group grant mode changed");
    Ok(())
}

/// Ask `guard` about every group of every tenant, one after the other.
async fn demand_no_assignment(
    modes: &dyn GrantModeRepo,
    guard: &dyn AssignmentCheck,
) -> Result<(), GrantModeError> {
    let mut last = None;
    loop {
        let page = modes.groups_after(last).await?;
        let Some(end) = page.last() else {
            return Ok(());
        };
        last = Some(end.group_id);
        for GroupRef {
            tenant_id,
            group_id,
        } in page
        {
            let assigned = guard
                .has_assignment(tenant_id, group_id)
                .await
                .map_err(|cause| GrantModeError::NoAnswer {
                    tenant_id,
                    group_id,
                    cause: Box::new(cause),
                })?;
            if assigned {
                return Err(GrantModeError::AssignmentLeft {
                    tenant_id,
                    group_id,
                });
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "grants_tests.rs"]
mod grants_tests;

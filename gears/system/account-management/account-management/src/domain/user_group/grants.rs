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
//! deployment last accepted, and [`settle_mode`] compares both at startup. A
//! process adds members only while the stored mode is its own.
//!
//! Contract: `docs/user-groups/features/feature-direct-membership.md`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Deserialize;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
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

impl fmt::Display for GrantMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        StoredGrantMode::from(*self).fmt(f)
    }
}

/// The mode in the database. It has one value more than [`GrantMode`], and
/// nobody can configure that one.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredGrantMode {
    /// See [`GrantMode::Disabled`].
    Disabled,
    /// See [`GrantMode::Required`].
    Required,
    /// Grants are being switched off: a process asks the guard whether a group
    /// still has an assignment. It is the mode of no process, so nobody adds a
    /// member. No reservation may become an assignment either. So what the
    /// guard has said about a group stays true until the switch is over.
    Closing,
}

impl StoredGrantMode {
    /// The `SMALLINT` encoding of the `user_group_grant_mode.mode` column.
    #[must_use]
    pub const fn as_smallint(self) -> i16 {
        match self {
            Self::Disabled => 0,
            Self::Required => 1,
            Self::Closing => 2,
        }
    }

    /// Decode `user_group_grant_mode.mode`. `None` for a value outside
    /// `{0, 1, 2}`.
    #[must_use]
    pub const fn from_smallint(value: i16) -> Option<Self> {
        match value {
            0 => Some(Self::Disabled),
            1 => Some(Self::Required),
            2 => Some(Self::Closing),
            _ => None,
        }
    }
}

impl From<GrantMode> for StoredGrantMode {
    fn from(mode: GrantMode) -> Self {
        match mode {
            GrantMode::Disabled => Self::Disabled,
            GrantMode::Required => Self::Required,
        }
    }
}

impl fmt::Display for StoredGrantMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "disabled",
            Self::Required => "required",
            Self::Closing => "closing",
        })
    }
}

/// The stored mode as a process has read it.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrantModeRecord {
    pub mode: StoredGrantMode,
    /// Goes up with every change, so it tells `closing` from a later `closing`.
    pub revision: i64,
}

/// Refuse what depends on the grant mode while another mode is stored than the
/// one of this process, or none. AM cannot tell which of the two is right, and a
/// wrong one would hand out roles without a check.
///
/// It is no conflict: the same request would fail here until the operator has
/// started every process with the same mode. The log has both modes, the client
/// does not get them.
///
/// # Errors
///
/// [`DomainError::ServiceUnavailable`] when the modes differ.
pub fn demand_stored_mode(
    process: GrantMode,
    stored: Option<StoredGrantMode>,
    tenant_id: Uuid,
) -> Result<(), DomainError> {
    if stored == Some(process.into()) {
        return Ok(());
    }
    Err(refuse_other_mode(process, stored, tenant_id))
}

/// The refusal of [`demand_stored_mode`], for a caller that has compared the modes
/// itself. It tells the operator.
#[must_use]
pub fn refuse_other_mode(
    process: GrantMode,
    stored: Option<StoredGrantMode>,
    tenant_id: Uuid,
) -> DomainError {
    report_other_mode(process, stored, tenant_id);
    DomainError::service_unavailable("the user group grant mode is being changed")
}

/// Tell the operator that another mode is stored than the one of this process,
/// or none, and what to do about it.
pub(crate) fn report_other_mode(
    process: GrantMode,
    stored: Option<StoredGrantMode>,
    tenant_id: Uuid,
) {
    let advice = if stored == Some(StoredGrantMode::Closing) {
        "a switch to `disabled` is in progress; no member can be added, authorization gets no \
         state of a group and no deletion of a group can end until it is over. Restart one replica \
         only if no replica is starting: then the switch was interrupted, and any start settles \
         the mode"
    } else {
        "the stored grant mode is not the one of this process; no member can be added, \
         authorization gets no state of a group and no deletion of a group can end. Restart one \
         replica with the wanted `user_groups.grants.mode` to settle it, also when all replicas \
         have that setting already"
    };
    tracing::error!(
        target: "am.lifecycle",
        %process,
        stored = %stored.map_or_else(|| "none".to_owned(), |stored| stored.to_string()),
        %tenant_id,
        "{advice}"
    );
}

/// Decides about the roles of user groups. No database connection may be held
/// during a call.
#[async_trait]
pub trait GrantAuthority: Send + Sync {
    /// The mode of this process.
    fn mode(&self) -> GrantMode;

    /// Whether the check of the mode at startup has passed, see
    /// [`settle_mode`]. Until then nothing that depends on the mode may be
    /// answered.
    ///
    /// # Errors
    ///
    /// [`DomainError::ServiceUnavailable`] when it has not passed.
    fn demand_accepted(&self) -> Result<(), DomainError>;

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
    async fn load(&self) -> Result<Option<GrantModeRecord>, DomainError>;

    /// Store the first mode. If another process has stored one in the meantime,
    /// it stays. Returns what is stored now.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn store_first(&self, mode: StoredGrantMode) -> Result<GrantModeRecord, DomainError>;

    /// Change the stored mode if nobody has changed it since `from` was read.
    /// Returns what is stored now, or `None` when somebody has. That holds also
    /// when the mode went away from `from` and came back.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn change(
        &self,
        from: GrantModeRecord,
        to: StoredGrantMode,
    ) -> Result<Option<GrantModeRecord>, DomainError>;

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
    #[error("the grant mode cannot change to `disabled` without the grant guard: {reason}")]
    NoGuard { reason: String },
    #[error(
        "the grant mode cannot change to `disabled`: user group {group_id} of tenant {tenant_id} \
         still has a role assignment or a reservation"
    )]
    AssignmentLeft { tenant_id: Uuid, group_id: Uuid },
    #[error(
        "the grant mode cannot change to `disabled`: the grant guard gave no answer about user \
         group {group_id} of tenant {tenant_id}"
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
    #[error("the start was cancelled before the grant mode was settled")]
    Cancelled,
    #[error("the stored grant mode or the user groups cannot be read: {}", .0.for_log())]
    Store(#[from] DomainError),
    /// A change of the stored mode has failed. After an outage nobody knows whether
    /// it was made.
    #[error("the grant mode could not be stored: {}", .0.for_log())]
    Write(#[source] DomainError),
}

/// The groups that the guard is asked about at the same time, at most.
const PARALLEL_QUESTIONS: usize = 8;

/// How long the database may still take when the start is cancelled.
const TIME_AFTER_CANCEL: Duration = Duration::from_secs(5);

/// Compare the configured mode with the stored one, and store the change if it
/// is allowed.
///
/// * The first start stores the configured mode.
/// * `required` can replace any stored mode at once.
/// * `disabled` replaces `required` only after `guard` has said for every group
///   of every tenant that it has no assignment. Without that check the roles of
///   a group would go to new members without a permission. The same holds for a
///   database with groups and no stored mode.
///
/// For that check `closing` is stored first. From then on no process adds a
/// member and no reservation becomes an assignment, so an answer of the guard
/// cannot get old. An assignment that was reserved before is seen by the guard.
/// If one is left, the guard gives no answer or `cancel` is cancelled, the mode
/// goes back to `required`. A process that dies in between leaves `closing`,
/// and additions stay refused until the next start settles it.
///
/// So do not drop the future to give up. Cancel `cancel` instead, and it ends
/// within seconds.
///
/// Every change is stored only if nobody has changed the mode since it was
/// read. A process that loses such a race reads the mode again and goes on if
/// it is the configured one, so that replicas with one configuration can start
/// together. Several of them can make the check at the same time.
///
/// `guard` is the one to ask, or the reason why there is none.
///
/// # Errors
///
/// [`GrantModeError`]. The process must not start then.
pub async fn settle_mode(
    configured: GrantMode,
    modes: &dyn GrantModeRepo,
    guard: Result<&dyn AssignmentCheck, String>,
    cancel: &CancellationToken,
) -> Result<(), GrantModeError> {
    match configured {
        GrantMode::Required => {
            finish_change(cancel, StoredGrantMode::Required, switch_on(modes)).await
        }
        GrantMode::Disabled => switch_off(modes, guard, cancel).await,
    }
}

/// Run a step that writes. When the start is cancelled the step may still end,
/// because nobody can tell whether a write that was given up is carried out.
/// But the process is about to end, so it has [`TIME_AFTER_CANCEL`] at most.
async fn finish<T>(
    cancel: &CancellationToken,
    step: impl Future<Output = Result<T, GrantModeError>>,
) -> Result<T, GrantModeError> {
    tokio::select! {
        biased;
        done = step => done,
        () = async {
            cancel.cancelled().await;
            tokio::time::sleep(TIME_AFTER_CANCEL).await;
        } => Err(GrantModeError::Cancelled),
    }
}

/// As [`finish`], for a step that can leave `mode` stored although it has failed:
/// it was given up, or the answer of the database got lost.
async fn finish_change<T>(
    cancel: &CancellationToken,
    mode: StoredGrantMode,
    step: impl Future<Output = Result<T, GrantModeError>>,
) -> Result<T, GrantModeError> {
    let done = finish(cancel, step).await;
    let failure = match &done {
        Err(failure @ GrantModeError::Cancelled) => failure,
        Err(failure @ GrantModeError::Write(err)) if err.is_transient() => failure,
        _ => return done,
    };
    let consequence = if mode == StoredGrantMode::Required {
        "replicas that run with `disabled` add no member, give authorization no state of a group \
         and end no deletion of a group"
    } else {
        "no replica can add a member"
    };
    tracing::warn!(
        target: "am.lifecycle",
        %failure,
        "the start has failed before the database had answered, so `{mode}` may be stored as the \
         user group grant mode. Then {consequence} until a restart of account management settles it"
    );
    done
}

async fn switch_on(modes: &dyn GrantModeRepo) -> Result<(), GrantModeError> {
    match modes.load().await? {
        None => store_first(modes, StoredGrantMode::Required).await,
        Some(stored) if stored.mode == StoredGrantMode::Required => Ok(()),
        Some(stored) => replace(modes, stored, StoredGrantMode::Required).await,
    }
}

async fn switch_off(
    modes: &dyn GrantModeRepo,
    guard: Result<&dyn AssignmentCheck, String>,
    cancel: &CancellationToken,
) -> Result<(), GrantModeError> {
    let begun = begin_closing(modes, guard);
    let begun = finish_change(cancel, StoredGrantMode::Closing, begun).await?;
    let Some((closing, guard)) = begun else {
        return Ok(());
    };
    let checked = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(GrantModeError::Cancelled),
        checked = demand_no_assignment(modes, guard) => checked,
    };
    if let Err(err) = checked {
        reopen(modes, closing, cancel).await;
        return Err(err);
    }
    let disabled = replace(modes, closing, StoredGrantMode::Disabled);
    finish_change(cancel, StoredGrantMode::Closing, disabled).await
}

/// Store `closing` if a check is needed before `disabled` can be stored. Returns
/// it with the guard to ask, or `None` when `disabled` is stored already.
async fn begin_closing<'a>(
    modes: &dyn GrantModeRepo,
    guard: Result<&'a dyn AssignmentCheck, String>,
) -> Result<Option<(GrantModeRecord, &'a dyn AssignmentCheck)>, GrantModeError> {
    let stored = modes.load().await?;
    if stored.is_some_and(|stored| stored.mode == StoredGrantMode::Disabled) {
        return Ok(None);
    }
    if stored.is_none() && modes.groups_after(None).await?.is_empty() {
        // A group that appears now gets no assignment either: without a stored
        // mode no reservation becomes one.
        store_first(modes, StoredGrantMode::Disabled).await?;
        return Ok(None);
    }
    let guard = guard.map_err(|reason| GrantModeError::NoGuard { reason })?;
    let found = match stored {
        Some(stored) if stored.mode == StoredGrantMode::Closing => stored,
        Some(stored) => match change(modes, stored, StoredGrantMode::Closing).await? {
            Some(closing) => closing,
            None => modes.load().await?.ok_or(GrantModeError::Overtaken)?,
        },
        None => {
            let first = modes.store_first(StoredGrantMode::Closing).await;
            first.map_err(GrantModeError::Write)?
        }
    };
    match found.mode {
        StoredGrantMode::Closing => Ok(Some((found, guard))),
        // Another process has settled it in the meantime.
        StoredGrantMode::Disabled => Ok(None),
        StoredGrantMode::Required => Err(GrantModeError::Overtaken),
    }
}

/// Store the first mode. Replicas of a new installation may all be the first.
async fn store_first(
    modes: &dyn GrantModeRepo,
    mode: StoredGrantMode,
) -> Result<(), GrantModeError> {
    let first = modes.store_first(mode).await;
    if first.map_err(GrantModeError::Write)?.mode == mode {
        Ok(())
    } else {
        Err(GrantModeError::Overtaken)
    }
}

/// Change the mode to `to`, or find that another process has done it.
async fn replace(
    modes: &dyn GrantModeRepo,
    from: GrantModeRecord,
    to: StoredGrantMode,
) -> Result<(), GrantModeError> {
    if change(modes, from, to).await?.is_some()
        || modes.load().await?.is_some_and(|stored| stored.mode == to)
    {
        Ok(())
    } else {
        Err(GrantModeError::Overtaken)
    }
}

async fn change(
    modes: &dyn GrantModeRepo,
    from: GrantModeRecord,
    to: StoredGrantMode,
) -> Result<Option<GrantModeRecord>, GrantModeError> {
    let changed = modes.change(from, to).await;
    let changed = changed.map_err(GrantModeError::Write)?;
    if changed.is_some() {
        tracing::info!(
            target: "am.lifecycle",
            from = %from.mode,
            %to,
            "user group grant mode changed"
        );
    }
    Ok(changed)
}

/// Go back from `closing` to `required` after a check that did not succeed. The
/// start fails for the reason of the check, whatever happens here.
async fn reopen(modes: &dyn GrantModeRepo, closing: GrantModeRecord, cancel: &CancellationToken) {
    match finish(cancel, change(modes, closing, StoredGrantMode::Required)).await {
        Ok(Some(_)) => {}
        Ok(None) => tracing::info!(
            target: "am.lifecycle",
            "another process has changed the user group grant mode in the meantime; it stays"
        ),
        Err(err) => tracing::error!(
            target: "am.lifecycle",
            error = %err,
            "the user group grant mode could not be set back and may still be `closing`; then no \
             member can be added until a start of account management settles it"
        ),
    }
}

/// Ask `guard` about every group of every tenant.
async fn demand_no_assignment(
    modes: &dyn GrantModeRepo,
    guard: &dyn AssignmentCheck,
) -> Result<(), GrantModeError> {
    let mut last = None;
    let mut asked = 0;
    loop {
        let page = modes.groups_after(last).await?;
        let Some(end) = page.last() else {
            return Ok(());
        };
        last = Some(end.group_id);
        asked += page.len();
        stream::iter(page)
            .map(Ok)
            .try_for_each_concurrent(PARALLEL_QUESTIONS, |group| {
                demand_no_assignment_on(guard, group)
            })
            .await?;
        tracing::info!(
            target: "am.lifecycle",
            groups = asked,
            "no role assignment on the user groups asked about so far"
        );
    }
}

async fn demand_no_assignment_on(
    guard: &dyn AssignmentCheck,
    GroupRef {
        tenant_id,
        group_id,
    }: GroupRef,
) -> Result<(), GrantModeError> {
    match guard.has_assignment(tenant_id, group_id).await {
        Ok(false) => Ok(()),
        Ok(true) => Err(GrantModeError::AssignmentLeft {
            tenant_id,
            group_id,
        }),
        Err(cause) => Err(GrantModeError::NoAnswer {
            tenant_id,
            group_id,
            cause: Box::new(cause),
        }),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "grants_tests.rs"]
mod grants_tests;

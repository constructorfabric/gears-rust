//! Production [`GrantAuthority`]: asks the grant guard that a gear of this
//! process published.
//!
//! The guard is fixed at startup, and nothing is looked up per request:
//!
//! * `init` takes the published instances of
//!   [`UserGroupGrantGuardSpecV1`](account_management_sdk::UserGroupGrantGuardSpecV1)
//!   with their documents ([`toolkit::GearCtx::admitted_plugin_instances`]).
//!   They come from the binary and its configuration, so a later change in the
//!   types registry cannot add a guard or change its declared policy.
//! * `post_init` calls [`PublishedGrantGuard::start`]. Every gear has bound its
//!   clients by then, in whatever order the gears were initialized.
//!
//! [`PublishedGrantGuard`] says yes only after `start` has accepted the mode of
//! this process. Until then, and if `start` fails, every question is answered
//! as unavailable.
//!
//! Every call to the guard is contained: it has a time limit, and an error, a
//! timeout and a panic are the same to the caller. The reason is in the log: as
//! an error for a panic, which is a defect of the guard, and as a warning for
//! the others. The reason of a refusal reaches the client and the audit, but
//! only in the form that the SDK documents. Every question is counted with its
//! outcome.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use account_management_sdk::{
    AssignmentPolicy, BlockingAssignments, MemberAddition, UserGroupGrantGuard,
    UserGroupGrantGuardError, UserGroupGrantGuardSpecV1, UserGroupGrantGuardUnavailable, reason,
};
use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit::plugins::{ContainedFailure, call_contained};
use toolkit_security::SecurityContext;
use types_registry_sdk::GtsInstanceId;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{
    DependencyMetricsPort, DependencyOp, DependencyOutcome, DependencyTarget, NoopMetrics,
};
use crate::domain::user_group::audit;
use crate::domain::user_group::grants::{
    AssignmentCheck, GrantAuthority, GrantMode, GrantModeRepo, settle_mode,
};

const NO_ANSWER: &str = "grant guard gave no answer";

/// The longest reason of a refusal that is passed on, in characters.
const LONGEST_REASON: usize = 64;

/// The grant authority of this process. See the module docs.
pub struct PublishedGrantGuard {
    mode: GrantMode,
    call_timeout: Duration,
    /// Every published guard with its document. Only one can be used, but a
    /// second one must be noticed.
    published: Vec<(GtsInstanceId, Value)>,
    metrics: Arc<dyn DependencyMetricsPort>,
    /// Set once by [`Self::start`].
    accepted: OnceLock<Accepted>,
}

/// Who answers in the mode that [`PublishedGrantGuard::start`] has accepted.
enum Accepted {
    /// Mode `disabled`: no group has a role, so there is nothing to ask.
    WithoutGuard,
    /// Mode `required`.
    WithGuard(BoundGuard),
}

impl PublishedGrantGuard {
    /// `published` is every guard that the gears of this process published, and
    /// `call_timeout` is the time limit of one call.
    #[must_use]
    pub fn new(
        mode: GrantMode,
        call_timeout: Duration,
        published: Vec<(GtsInstanceId, Value)>,
    ) -> Self {
        Self {
            mode,
            call_timeout,
            published,
            metrics: Arc::new(NoopMetrics),
            accepted: OnceLock::new(),
        }
    }

    /// Count the questions to the guard here.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn DependencyMetricsPort>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Find the guard in `hub`, check it, and compare the configured mode with
    /// the one in `modes`, see [`settle_mode`]. Call it once, after every gear
    /// has bound its clients. To give up, cancel `cancel` and wait for the end.
    ///
    /// # Errors
    ///
    /// The mode of this process is not acceptable, and the message says why.
    /// The process must not start then. There is no fallback to `disabled`.
    pub async fn start(
        &self,
        hub: &ClientHub,
        modes: &dyn GrantModeRepo,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let guard = self.find_guard(hub);
        let accepted = match self.mode {
            GrantMode::Disabled => Accepted::WithoutGuard,
            GrantMode::Required => guard
                .clone()
                .and_then(BoundGuard::demand_roster_independent)
                .map(Accepted::WithGuard)
                .map_err(|reason| {
                    anyhow::anyhow!("user_groups.grants.mode is `required`, but {reason}")
                })?,
        };
        let check = guard
            .as_ref()
            .map(|guard| guard as &dyn AssignmentCheck)
            .map_err(Clone::clone);
        settle_mode(self.mode, modes, check, cancel).await?;
        self.accepted
            .set(accepted)
            .map_err(|_| anyhow::anyhow!("the grant mode is already accepted"))?;
        tracing::info!(
            target: "am.lifecycle",
            mode = %self.mode,
            guards = ?self.ids(),
            "user group grant mode accepted"
        );
        if self.mode == GrantMode::Disabled && !self.published.is_empty() {
            tracing::warn!(
                target: "am.lifecycle",
                guards = ?self.ids(),
                "a grant guard is published and not used, because user_groups.grants.mode is \
                 `disabled`: roles cannot be assigned to user groups, and new members are not \
                 checked"
            );
        }
        Ok(())
    }

    /// The one published guard with its client, or the reason why there is
    /// none.
    fn find_guard(&self, hub: &ClientHub) -> Result<BoundGuard, String> {
        let (id, document) = match self.published.as_slice() {
            [guard] => guard,
            [] => return Err("no grant guard is published in this process".to_owned()),
            several => {
                return Err(format!(
                    "{} grant guards are published and only one can decide: {}",
                    several.len(),
                    self.ids().join(", ")
                ));
            }
        };
        let client = hub
            .try_get_scoped::<dyn UserGroupGrantGuard>(&ClientScope::gts_id(id.as_ref()))
            .ok_or_else(|| {
                format!(
                    "grant guard {id} is published and has no client in this process; its gear \
                     must bind it in `init`"
                )
            })?;
        Ok(BoundGuard {
            id: id.clone(),
            policy: declared_policy(document),
            client,
            call_timeout: self.call_timeout,
            metrics: Arc::clone(&self.metrics),
        })
    }

    fn ids(&self) -> Vec<&str> {
        self.published.iter().map(|(id, _)| id.as_ref()).collect()
    }

    fn accepted(&self) -> Result<&Accepted, DomainError> {
        self.accepted.get().ok_or_else(|| {
            DomainError::service_unavailable("the user group grant mode is not accepted yet")
        })
    }
}

#[async_trait]
impl GrantAuthority for PublishedGrantGuard {
    fn mode(&self) -> GrantMode {
        self.mode
    }

    fn demand_accepted(&self) -> Result<(), DomainError> {
        self.accepted().map(|_| ())
    }

    async fn admit_addition(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        match self.accepted()? {
            Accepted::WithoutGuard => Ok(()),
            Accepted::WithGuard(guard) => {
                let addition = MemberAddition::new(tenant_id, group_id, user_id);
                guard.check_addition(ctx, &addition).await
            }
        }
    }

    async fn blocks_deletion(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError> {
        match self.accepted()? {
            Accepted::WithoutGuard => Ok(false),
            Accepted::WithGuard(guard) => guard.has_assignment(tenant_id, group_id).await,
        }
    }
}

/// A published guard and its client.
#[derive(Clone)]
struct BoundGuard {
    id: GtsInstanceId,
    /// The policy in the published document, or why it cannot be read.
    policy: Result<AssignmentPolicy, String>,
    client: Arc<dyn UserGroupGrantGuard>,
    call_timeout: Duration,
    metrics: Arc<dyn DependencyMetricsPort>,
}

/// Why a question has no answer that can be used.
#[derive(Debug, Error)]
enum Failure {
    #[error("refused ({reason}): {detail}")]
    Refused { reason: String, detail: String },
    #[error("{0}")]
    Undecided(UserGroupGrantGuardError),
    #[error("no answer within {0:?}; cancelled")]
    TimedOut(Duration),
    #[error("panicked")]
    Panicked,
}

impl Failure {
    fn outcome(&self) -> DependencyOutcome {
        match self {
            Self::Refused { .. } => DependencyOutcome::REFUSED,
            Self::Undecided(_) => DependencyOutcome::UNAVAILABLE,
            Self::TimedOut(_) => DependencyOutcome::TIMEOUT,
            Self::Panicked => DependencyOutcome::PANICKED,
        }
    }
}

impl BoundGuard {
    fn demand_roster_independent(self) -> Result<Self, String> {
        match &self.policy {
            Ok(AssignmentPolicy::RosterIndependent) => Ok(self),
            Ok(AssignmentPolicy::RosterDependent) => Err(format!(
                "the policy of grant guard {} depends on the roster of the group; a member could \
                 get a role that the caller may not assign",
                self.id
            )),
            // A policy that this build does not know is no permission to start.
            Ok(unknown) => Err(format!(
                "AM does not know the policy {unknown:?} of grant guard {}",
                self.id
            )),
            Err(reason) => Err(format!(
                "grant guard {} declares no assignment policy that AM knows: {reason}",
                self.id
            )),
        }
    }

    async fn check_addition(
        &self,
        ctx: &SecurityContext,
        addition: &MemberAddition,
    ) -> Result<(), DomainError> {
        let MemberAddition {
            tenant_id,
            group_id,
            ..
        } = *addition;
        let call = async { self.client.check_member_addition(ctx, addition).await };
        let question = DependencyOp::CheckMemberAddition;
        match self.ask(question, call).await {
            Ok(()) => Ok(()),
            Err(Failure::Refused { reason, detail }) => {
                tracing::warn!(
                    target: "am.domain",
                    guard = %self.id,
                    %tenant_id,
                    %group_id,
                    %reason,
                    %detail,
                    "grant guard refused a new member"
                );
                Err(DomainError::UserGroupGrantRefused { reason, detail })
            }
            Err(failure) => Err(self.no_answer(tenant_id, group_id, &failure)),
        }
    }

    /// Run one call to the guard and count it. `call` must not touch the guard
    /// before it is polled, so that a panic is caught wherever it happens.
    async fn ask<T>(
        &self,
        question: DependencyOp,
        call: impl Future<Output = Result<T, UserGroupGrantGuardError>>,
    ) -> Result<T, Failure> {
        let answer = match call_contained(self.call_timeout, call).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(UserGroupGrantGuardError::Refused { reason, detail })) => {
                let reason = self.reason_to_pass_on(reason);
                Err(Failure::Refused { reason, detail })
            }
            // The error is non-exhaustive: a kind that this build does not know
            // is no answer either.
            Ok(Err(other)) => Err(Failure::Undecided(other)),
            Err(ContainedFailure::Elapsed) => Err(Failure::TimedOut(self.call_timeout)),
            Err(ContainedFailure::Panicked) => Err(Failure::Panicked),
        };
        let outcome = answer
            .as_ref()
            .map_or_else(Failure::outcome, |_| DependencyOutcome::SUCCESS);
        self.metrics
            .dependency_health(question, DependencyTarget::GrantGuard, Some(outcome));
        answer
    }

    /// The reason that the guard gave for a refusal, if it has the documented
    /// form. The client and the audit get it, so nothing else may pass here, and
    /// not into the log either.
    fn reason_to_pass_on(&self, reason: String) -> String {
        if is_documented_reason(&reason) {
            return reason;
        }
        let replacement = reason::permission::REFUSED_BY_GRANT_AUTHORITY;
        tracing::error!(
            target: "am.domain",
            guard = %self.id,
            replacement,
            "grant guard gave a reason that is not an UPPER_SNAKE token of at most \
             {LONGEST_REASON} characters, or that belongs to account management"
        );
        replacement.to_owned()
    }

    /// The client learns only that there is no answer. The log has the reason.
    fn no_answer(&self, tenant_id: Uuid, group_id: Uuid, failure: &Failure) -> DomainError {
        if matches!(failure, Failure::Panicked) {
            tracing::error!(
                target: "am.domain",
                guard = %self.id,
                %tenant_id,
                %group_id,
                %failure,
                "{NO_ANSWER}"
            );
        } else {
            tracing::warn!(
                target: "am.domain",
                guard = %self.id,
                %tenant_id,
                %group_id,
                %failure,
                "{NO_ANSWER}"
            );
        }
        DomainError::service_unavailable("the grant authority could not decide")
    }
}

#[async_trait]
impl AssignmentCheck for BoundGuard {
    async fn has_assignment(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError> {
        let call = async {
            let answer = self.client.has_blocking_assignments(tenant_id, group_id);
            let answer = answer
                .await
                .map_err(|UserGroupGrantGuardUnavailable { detail }| {
                    UserGroupGrantGuardError::Unavailable { detail }
                })?;
            Ok(answer == BlockingAssignments::Present)
        };
        self.ask(DependencyOp::HasBlockingAssignments, call)
            .await
            .map_err(|failure| self.no_answer(tenant_id, group_id, &failure))
    }
}

/// See [`UserGroupGrantGuardError::Refused`].
fn is_documented_reason(reason: &str) -> bool {
    let is_token_byte = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_';
    reason.starts_with(|c: char| c.is_ascii_uppercase())
        && reason.len() <= LONGEST_REASON
        && reason.bytes().all(is_token_byte)
        && !audit::is_own_reason(reason)
}

/// The policy that a guard declared in its published document.
fn declared_policy(document: &Value) -> Result<AssignmentPolicy, String> {
    serde_json::from_value::<PluginV1<UserGroupGrantGuardSpecV1>>(document.clone())
        .map(|guard| guard.properties.assignment_policy)
        .map_err(|err| err.to_string())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "guard_tests.rs"]
mod guard_tests;

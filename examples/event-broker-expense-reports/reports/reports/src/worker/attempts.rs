//! The worker role's start-up, tried again until it runs or is cancelled.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use toolkit_taskward::{Directive, WorkerAction, WorkerBuilder, WorkerTask};

use crate::config::WorkerTenant;

use super::{
    RunningWorker, SignInFailure, WorkerIdentity, WorkerIdentityError, WorkerReadiness,
    WorkerSignIn, WorkerStart, WorkerWiringError,
};

/// How long one tenant's sign-in may take before it counts as unreachable.
/// The token endpoint client retries a transport error, a timeout or a 429 up
/// to three times (`libs/toolkit-http/src/config.rs:951-960`), and each
/// request waits up to 5 s for the identity provider
/// (`examples/event-broker-expense-reports/reports/reports/src/worker/identity.rs:65-68`),
/// so one attempt can run well past 5 s; each attempt is capped at 20 s.
const SIGN_IN_ATTEMPT_BOUND: Duration = Duration::from_secs(20);

/// The wait after the first failed start-up attempt. It drives a time-based
/// retry: nothing notifies the worker when the identity provider or the
/// broker comes back. The wait doubles after each further failed attempt, up
/// to [`RETRY_CAP`]. Bound: the second attempt begins 1 s after the first one
/// failed.
const FIRST_RETRY: Duration = Duration::from_secs(1);

/// The longest wait between a failed start-up attempt and the next, for the
/// same time-based retry as [`FIRST_RETRY`]. Bound: once what an attempt
/// failed on is back, the next attempt begins within 30 s, and a worker whose
/// start-up keeps failing makes at most one attempt per 30 s after the sixth.
const RETRY_CAP: Duration = Duration::from_secs(30);

/// How long a start-up pass may go on once the gear is stopped before it is
/// dropped. A sign-in is dropped at once; only a wiring start runs on, and it
/// finishes within seconds while the broker answers. Against a broker that
/// never answers it is dropped at this bound, which leaves no consumer
/// running: the wiring start spawns the supervisors after its last broker
/// call. With the supervisors' own 10 s grace, the worker's whole stop fits
/// the gear's 30 s stop timeout while the broker answers (the arithmetic is
/// in [`super::RunningWorker::stop`]).
const START_STOP_GRACE: Duration = Duration::from_secs(10);

/// Repeats the worker role's start-up until it runs or is cancelled, as a
/// taskward worker run in place: each pass is one attempt, which signs in the
/// tenants not yet signed in, then starts the wiring for every tenant.
///
/// A failed attempt is logged and the pass sleeps the backoff, a wait the
/// worker's cancel cuts short. An attempt that started the wiring stores it
/// in the [`StartState`] and the worker goes idle until the cancel. A tenant
/// that signed in stays signed in across attempts.
#[derive(Debug)]
pub struct StartAttempts<'a> {
    sign_in: &'a WorkerSignIn,
    start: &'a WorkerStart,
    readiness: &'a WorkerReadiness,
    tenants: &'a [WorkerTenant],
    state: &'a mut StartState,
}

/// What the worker role's start-up got so far, for `serve` to stop once it is
/// cancelled.
#[derive(Debug, Default)]
pub struct StartState {
    /// Every tenant signed in so far, in configuration order once the wiring
    /// started; each still to be shut down.
    pub identities: Vec<Arc<WorkerIdentity>>,
    /// The started wiring, once an attempt started it.
    pub running: Option<RunningWorker>,
    /// The attempts made so far, for the backoff.
    attempt: u32,
}

impl<'a> StartAttempts<'a> {
    /// Attempts that sign in `tenants`' clients with `sign_in`, start the
    /// wiring with `start`, name `readiness`'s replica in their lines, and
    /// keep what they got in `state`.
    #[must_use]
    pub fn new(
        sign_in: &'a WorkerSignIn,
        start: &'a WorkerStart,
        readiness: &'a WorkerReadiness,
        tenants: &'a [WorkerTenant],
        state: &'a mut StartState,
    ) -> Self {
        Self {
            sign_in,
            start,
            readiness,
            tenants,
            state,
        }
    }

    /// The worker that runs these attempts until `cancel`, its first pass at
    /// once. It borrows the attempts, so it is run in place, not spawned.
    #[must_use]
    pub fn into_worker(self, cancel: CancellationToken) -> WorkerTask<Self> {
        let first_pass = Arc::new(Notify::new());
        first_pass.notify_one();
        WorkerBuilder::new("reports-worker-start", cancel)
            .notifier(first_pass)
            .stop_grace(START_STOP_GRACE)
            .build(self)
    }

    /// One pass: once the wiring started, nothing (no wakeup comes after
    /// that pass, so this is a guard only); else one attempt. A failed
    /// attempt is logged and followed by the backoff.
    async fn pass(&mut self, cancel: &CancellationToken) -> Directive {
        if self.state.running.is_some() {
            return Directive::idle();
        }
        self.state.attempt = self.state.attempt.saturating_add(1);
        match self.attempt(cancel).await {
            Ok(AttemptEnd::Started(running)) => {
                self.state.running = Some(running);
                Directive::idle()
            }
            Ok(AttemptEnd::Cancelled) => Directive::idle(),
            Err(error) => {
                let attempt = self.state.attempt;
                let retry_in = Self::backoff(attempt);
                tracing::warn!(
                    replica = %self.readiness.replica(),
                    attempt,
                    retry_in_ms = u64::try_from(retry_in.as_millis()).unwrap_or(u64::MAX),
                    error = %error,
                    "worker start failed; trying again"
                );
                Directive::sleep(retry_in)
            }
        }
    }

    /// One attempt: signs in each tenant without an identity, in
    /// configuration order, and once every tenant has one, starts the wiring.
    /// Ends as soon as `cancel` fires during a sign-in; a wiring start is let
    /// run, up to the worker's stop grace.
    async fn attempt(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<AttemptEnd, StartAttemptError> {
        let identities = &mut self.state.identities;
        let mut failures = Vec::new();
        for tenant in self.tenants {
            if identities
                .iter()
                .any(|identity| identity.tenant_id == tenant.tenant_id())
            {
                continue;
            }
            let signed_in = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(AttemptEnd::Cancelled),
                signed_in = Self::sign_in_once(self.sign_in, tenant) => signed_in,
            };
            match signed_in {
                Ok(identity) => identities.push(Arc::new(identity)),
                Err(error) => {
                    let message = match error.kind {
                        SignInFailure::Refused { .. } => {
                            "worker service token refused by the identity provider"
                        }
                        _ => "worker sign-in failed",
                    };
                    tracing::warn!(
                        tenant = %error.tenant_id,
                        client_id = %error.client_id,
                        kind = %error.kind,
                        "{message}"
                    );
                    failures.push(error);
                }
            }
        }
        if !failures.is_empty() {
            return Err(WorkerStartError { failures }.into());
        }
        identities.sort_by_key(|identity| {
            self.tenants
                .iter()
                .position(|tenant| tenant.tenant_id() == identity.tenant_id)
        });
        Ok(AttemptEnd::Started(self.start.start(identities).await?))
    }

    /// One sign-in for `tenant` with `sign_in`, bounded by
    /// [`SIGN_IN_ATTEMPT_BOUND`]; an elapsed bound is
    /// [`SignInFailure::Unreachable`]. Dropping the sign-in drops its token
    /// provider, which cancels the provider's task. It takes `sign_in`, not
    /// `self`, because the attempt holds the identities mutably meanwhile.
    async fn sign_in_once(
        sign_in: &WorkerSignIn,
        tenant: &WorkerTenant,
    ) -> Result<WorkerIdentity, WorkerIdentityError> {
        tokio::time::timeout(SIGN_IN_ATTEMPT_BOUND, sign_in.sign_in(tenant))
            .await
            .unwrap_or_else(|_| {
                Err(WorkerIdentityError {
                    tenant_id: tenant.tenant_id(),
                    client_id: tenant.client_id().to_owned(),
                    kind: SignInFailure::Unreachable,
                })
            })
    }

    /// The wait after failed attempt `attempt` (1-based):
    /// `min(FIRST_RETRY x 2^(attempt - 1), RETRY_CAP)`.
    pub(super) fn backoff(attempt: u32) -> Duration {
        let factor = 2_u32.saturating_pow(attempt.saturating_sub(1));
        FIRST_RETRY.saturating_mul(factor).min(RETRY_CAP)
    }
}

impl WorkerAction for StartAttempts<'_> {
    type Payload = ();
    type Error = Infallible;

    /// Never an `Err`: the worker would then wait for a wakeup, and the
    /// attempts time their own retries.
    async fn execute(&mut self, cancel: &CancellationToken) -> Result<Directive, Infallible> {
        Ok(self.pass(cancel).await)
    }
}

/// How one start-up attempt ended without an error.
enum AttemptEnd {
    Started(RunningWorker),
    Cancelled,
}

/// Why one start-up attempt failed.
#[derive(Debug, thiserror::Error)]
enum StartAttemptError {
    #[error(transparent)]
    SignIn(#[from] WorkerStartError),
    #[error(transparent)]
    Wiring(#[from] WorkerWiringError),
}

/// The tenants whose clients did not sign in in one start-up attempt, each
/// failure in configuration order, joined by `; `.
#[derive(Debug, thiserror::Error)]
#[error(
    "{}",
    .failures.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
)]
struct WorkerStartError {
    failures: Vec<WorkerIdentityError>,
}

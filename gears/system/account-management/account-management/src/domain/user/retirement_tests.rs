//! The deletion of a user from the request to the last hook, and the sweep over
//! the deletions that stopped on the way.
//!
//! Every fake reports its steps to one [`Steps`], so a test sees their order and
//! can stop the work at any of them, as a crash would.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "tests")]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management_sdk::{
    IdpDeprovisionUserRequest, IdpGetUserRequest, IdpPluginClient, IdpUser, IdpUserDuplicateField,
    IdpUserOperationFailure, PrincipalLifecycleEvent, PrincipalLifecycleHookError,
};
use async_trait::async_trait;
use futures::future::BoxFuture;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::service_tests::cleanup::{FakeMembershipRgClient, rg_denied, rg_invalid};
use super::service_tests::{ctx, registry_with_test_tenant_type, seed_tenant};
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{UserDeletionMetricsPort, UserDeletionSweepOutcome};
use crate::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use crate::domain::system_actor::AM_SYSTEM_ACTOR_UUID;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::{FakeTenantRepo, mock_enforcer};
use crate::domain::user::pending_deprovision::DeletionPhase::{
    self, Completed, Confirmed, Pending,
};
use crate::domain::user::pending_deprovision::{PendingDeprovisionRepo, SETTLE_AFTER};
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user::retirement::UserDeletionSweep;
use crate::domain::user::service::{DELETION_LIMIT, OUTCOME_UNKNOWN, UserService};
use crate::domain::user::test_support::{FakePendingDeprovisions, Moment, Steps};
use crate::domain::user_group::audit::RequestedBy;

const TENANT: Uuid = Uuid::from_u128(0x71);
const ELSEWHERE: Uuid = Uuid::from_u128(0x72);
const USER: Uuid = Uuid::from_u128(0x1);

/// The time limit of a pass.
const PASS: Duration = Duration::from_secs(60);

const JUST_BEFORE: Duration = Duration::from_secs(SETTLE_AFTER.as_secs() - 1);

/// What follows after the provider has said that the user is gone.
const AFTER_THE_IDP: [&str; 4] = ["confirmed", "resource_group", "hook", "completed"];

// ── Fakes ────────────────────────────────────────────────────────────

type Failure = IdpUserOperationFailure;

/// How the provider answers a deletion, and what happens before it does.
type PlannedAnswer = (Option<Failure>, BoxFuture<'static, ()>);

/// A provider with users of one tenant.
#[derive(Default)]
struct Directory {
    users: Mutex<HashSet<Uuid>>,
    /// The next ones. Without a plan the user is deleted.
    deletions: Mutex<VecDeque<PlannedAnswer>>,
    /// The users that cannot be read.
    unreadable: Mutex<HashMap<Uuid, Failure>>,
    /// Never answer a read.
    silent: Mutex<bool>,
    /// The user whose read panics.
    panics_at: Mutex<Option<Uuid>>,
    /// What happens during the next read.
    during_read: Mutex<Option<BoxFuture<'static, ()>>>,
    reads: Mutex<Vec<(Uuid, Uuid)>>,
    steps: Arc<Steps>,
}

impl Directory {
    fn has(&self, user: Uuid) -> bool {
        self.users.lock().unwrap().contains(&user)
    }

    fn fail_next(&self, failure: Failure) {
        self.answer_next(Some(failure), async {});
    }

    fn answer_next(
        &self,
        failure: Option<Failure>,
        meanwhile: impl Future<Output = ()> + Send + 'static,
    ) {
        let mut deletions = self.deletions.lock().unwrap();
        deletions.push_back((failure, Box::pin(meanwhile)));
    }

    fn break_reads_of(&self, user: Uuid, failure: Failure) {
        self.unreadable.lock().unwrap().insert(user, failure);
    }

    /// Who was read, and under which subject.
    fn take_reads(&self) -> Vec<(Uuid, Uuid)> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

#[async_trait]
impl IdpPluginClient for Directory {
    async fn get_user(
        &self,
        ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, Failure> {
        let user = req.user_id;
        self.reads.lock().unwrap().push((user, ctx.subject_id()));
        if *self.silent.lock().unwrap() {
            std::future::pending::<()>().await;
        }
        let panics_at = *self.panics_at.lock().unwrap();
        assert_ne!(panics_at, Some(user), "a defect of the plugin");
        let meanwhile = self.during_read.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        if let Some(failure) = self.unreadable.lock().unwrap().get(&user) {
            return Err(failure.clone());
        }
        if self.has(user) {
            Ok(IdpUser::new(user, "user"))
        } else {
            Err(Failure::NotFound {
                detail: "no such user".to_owned(),
            })
        }
    }

    async fn deprovision_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpDeprovisionUserRequest,
    ) -> Result<(), Failure> {
        let planned = self.deletions.lock().unwrap().pop_front();
        let failure = match planned {
            Some((failure, meanwhile)) => {
                meanwhile.await;
                failure
            }
            None => None,
        };
        let delete = || {
            if let Some(failure) = failure {
                return Err(failure);
            }
            self.users.lock().unwrap().remove(&req.user_id);
            Ok(())
        };
        let answer = self.steps.run("delete", delete).await;
        answer.expect("nobody breaks this step")
    }
}

/// The hooks of other gears.
struct Hooks {
    /// The time that they need.
    takes: Mutex<Duration>,
    /// Why they refuse for good.
    refuses: Mutex<Option<String>>,
    /// What happens while they hear of the next event.
    meanwhile: Mutex<Option<BoxFuture<'static, ()>>>,
    steps: Arc<Steps>,
    told_by: Mutex<Vec<Uuid>>,
}

#[async_trait]
impl PrincipalLifecycleNotifier for Hooks {
    async fn notify(
        &self,
        ctx: &SecurityContext,
        event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError> {
        assert!(
            matches!(event, PrincipalLifecycleEvent::UserDeprovisioned { tenant_id, .. }
                if [TENANT, ELSEWHERE].contains(tenant_id)),
            "{event:?}"
        );
        let takes = *self.takes.lock().unwrap();
        tokio::time::sleep(takes).await;
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        if let Some(detail) = self.refuses.lock().unwrap().clone() {
            return Err(PrincipalLifecycleHookError::Terminal { detail });
        }
        let told = || self.told_by.lock().unwrap().push(ctx.subject_id());
        let result = self.steps.run("hook", told).await;
        result.ok_or_else(|| PrincipalLifecycleHookError::Retryable {
            detail: "down".to_owned(),
        })
    }
}

#[derive(Default)]
struct Metrics {
    swept: Mutex<HashMap<UserDeletionSweepOutcome, u64>>,
    phases: Mutex<HashMap<&'static str, u64>>,
    oldest: Mutex<Option<Duration>>,
}

impl UserDeletionMetricsPort for Metrics {
    fn user_deletions(&self, phase: DeletionPhase, count: u64) {
        self.phases.lock().unwrap().insert(phase.as_str(), count);
    }

    fn user_deletion_oldest_unfinished(&self, age: Duration) {
        *self.oldest.lock().unwrap() = Some(age);
    }

    fn user_deletion_sweep(&self, outcome: UserDeletionSweepOutcome, deletions: u64) {
        *self.swept.lock().unwrap().entry(outcome).or_default() += deletions;
    }
}

struct Fixture {
    users: Arc<UserService>,
    sweep: UserDeletionSweep,
    idp: Arc<Directory>,
    deletions: Arc<FakePendingDeprovisions>,
    hooks: Arc<Hooks>,
    resource_group: Arc<FakeMembershipRgClient>,
    metrics: Arc<Metrics>,
    registry: Arc<MockTypesRegistry>,
    steps: Arc<Steps>,
}

impl Fixture {
    /// An active tenant with [`USER`].
    fn new() -> Self {
        Self::in_tenant(TenantStatus::Active)
    }

    fn in_tenant(status: TenantStatus) -> Self {
        let steps = Arc::new(Steps::default());
        let tenants = Arc::new(FakeTenantRepo::new());
        seed_tenant(&tenants, TENANT, None, status, "acme");
        let registry = Arc::new(registry_with_test_tenant_type());
        let idp = Arc::new(Directory {
            users: Mutex::new(HashSet::from([USER])),
            steps: Arc::clone(&steps),
            ..Directory::default()
        });
        let deletions = Arc::new(FakePendingDeprovisions::with_steps(Arc::clone(&steps)));
        let hooks = Arc::new(Hooks {
            takes: Mutex::default(),
            refuses: Mutex::default(),
            meanwhile: Mutex::default(),
            steps: Arc::clone(&steps),
            told_by: Mutex::default(),
        });
        let resource_group = FakeMembershipRgClient::with_steps(TENANT, Arc::clone(&steps));
        let resource_group = Arc::new(resource_group);
        let users = UserService::new(
            Arc::clone(&tenants) as _,
            Arc::clone(&idp) as _,
            Arc::clone(&registry) as _,
            mock_enforcer(),
            Arc::clone(&deletions) as _,
        )
        .with_rg_membership_cleanup(Arc::clone(&resource_group) as _)
        .with_principal_lifecycle(Arc::clone(&hooks) as _);
        let users = Arc::new(users);
        let metrics = Arc::new(Metrics::default());
        let point_read = UserPointRead::new(
            tenants as _,
            Arc::clone(&idp) as _,
            Arc::clone(&registry) as _,
        );
        let sweep = UserDeletionSweep::new(
            Arc::clone(&users),
            Arc::clone(&deletions) as _,
            point_read,
            Arc::clone(&registry) as _,
            Arc::clone(&metrics) as _,
        );
        Self {
            users,
            sweep,
            idp,
            deletions,
            hooks,
            resource_group,
            metrics,
            registry,
            steps,
        }
    }

    async fn delete(&self) -> Result<(), DomainError> {
        self.users.delete_user(&ctx(), TENANT, USER).await
    }

    async fn sweep(&self) {
        self.sweep.run(tokio::time::Instant::now() + PASS).await;
    }

    /// Sweep after the user deletions have stood still for long enough.
    async fn sweep_later(&self) {
        self.deletions.pass(SETTLE_AFTER);
        self.sweep().await;
    }

    fn phase(&self) -> Option<DeletionPhase> {
        self.deletions.phase(TENANT, USER)
    }

    fn swept(&self) -> HashMap<UserDeletionSweepOutcome, u64> {
        std::mem::take(&mut *self.metrics.swept.lock().unwrap())
    }
}

fn unavailable() -> Failure {
    Failure::Unavailable {
        detail: "timeout".to_owned(),
    }
}

fn rejected() -> Failure {
    Failure::Rejected {
        detail: "not managed here".to_owned(),
    }
}

// ── The request ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_deletion_removes_the_links_then_cleans_up_then_tells_the_hooks() {
    let f = Fixture::new();

    f.delete().await.expect("deleted");

    let expected = [&["begin", "delete"][..], &AFTER_THE_IDP].concat();
    assert_eq!(f.steps.take(), expected);
    assert_eq!(f.phase(), Some(Completed), "additions are still refused");
    let [Some(by)] = &f.deletions.confirmed_by()[..] else {
        panic!("the caller is behind the removal of the links");
    };
    assert_eq!(by.actor.subject_id, ctx().subject_id());

    f.delete().await.expect("nothing to do");
    assert!(
        f.steps.take().is_empty(),
        "a finished deletion starts nothing"
    );
}

/// The plugin folds an absent user into success. One that says it as a failure
/// says the same: this user is gone.
#[tokio::test]
async fn a_user_that_the_idp_does_not_find_counts_as_deleted() {
    let f = Fixture::new();
    f.idp.fail_next(Failure::NotFound {
        detail: "gone".to_owned(),
    });

    f.delete().await.expect("deleted");

    let expected = [&["begin", "delete"][..], &AFTER_THE_IDP].concat();
    assert_eq!(f.steps.take(), expected);
}

#[tokio::test]
async fn a_refusal_withdraws_the_deletion() {
    let refusals = [
        rejected(),
        Failure::UnsupportedOperation {
            detail: "read-only".to_owned(),
        },
    ];
    for refusal in refusals {
        let f = Fixture::new();
        f.idp.fail_next(refusal.clone());

        let err = f.delete().await.expect_err("refused");

        let expected = match refusal {
            Failure::Rejected { .. } => matches!(err, DomainError::Validation { .. }),
            _ => matches!(err, DomainError::UnsupportedOperation { .. }),
        };
        assert!(expected, "{refusal:?}: {err:?}");
        assert_eq!(f.steps.take(), ["begin", "delete", "refused"]);
        assert_eq!(f.phase(), None, "the user can be added to groups again");
    }
}

/// The caller must get the reason of the provider, whatever becomes of the
/// record. The sweep finds the user and removes the record later.
#[tokio::test]
async fn a_refusal_that_cannot_be_stored_is_still_the_answer() {
    let f = Fixture::new();
    f.idp.fail_next(rejected());
    f.steps.break_step(Some("refused"));

    let err = f.delete().await.expect_err("refused");

    assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
    assert_eq!(f.phase(), Some(Pending));
    f.sweep_later().await;
    assert_eq!(f.phase(), None);
}

/// Everything but a clean refusal and an explicit "not found" leaves open
/// whether the user is gone. The caller hears that and not what the provider
/// said, because the text of a nonsensical failure would be about something
/// else. The log has it.
#[tracing_test::traced_test]
#[tokio::test]
async fn an_unknown_outcome_leaves_the_deletion_pending_and_the_answer_says_so() {
    let detail = || "for alice@example.com".to_owned();
    let failures = [
        unavailable(),
        Failure::InvalidRecord { detail: detail() },
        Failure::PasswordPolicy { detail: detail() },
        Failure::DuplicateUser {
            field: IdpUserDuplicateField::Email,
            detail: detail(),
        },
        Failure::FieldNotWritable {
            fields: Vec::new(),
            detail: detail(),
        },
    ];
    for failure in failures {
        let f = Fixture::new();
        f.idp.fail_next(failure.clone());

        let err = f.delete().await.expect_err("unknown");

        let answer = CanonicalError::from(err);
        assert_eq!(answer.status_code(), 503, "{failure:?}");
        assert_eq!(answer.detail(), OUTCOME_UNKNOWN, "{failure:?}");
        assert!(logs_contain(failure.as_metric_label()), "{failure:?}");
        assert_eq!(f.steps.take(), ["begin", "delete"], "{failure:?}");
        assert_eq!(f.phase(), Some(Pending), "{failure:?}");
    }
    assert!(!logs_contain("alice"), "the text of the provider");
    logs_assert(|lines| {
        let of_the_idp: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("am.idp"))
            .collect();
        if of_the_idp.len() != 5 {
            return Err(format!("one line for each failure, got {of_the_idp:?}"));
        }
        let digest = |line: &&&str| line.contains("provider_detail_digest=");
        if of_the_idp.iter().all(digest) {
            Ok(())
        } else {
            Err(format!("no digest: {of_the_idp:?}"))
        }
    });
}

#[tokio::test]
async fn a_repeated_request_for_a_user_that_is_gone_asks_the_idp_for_no_deletion() {
    for phase in [Pending, Confirmed] {
        let f = Fixture::new();
        f.idp.users.lock().unwrap().clear();
        f.deletions.insert(TENANT, USER, phase);

        f.delete().await.expect("finished");

        assert_eq!(f.steps.take(), AFTER_THE_IDP, "{phase:?}");
        assert_eq!(f.phase(), Some(Completed), "{phase:?}");
    }
}

#[tokio::test]
async fn a_deletion_of_a_user_that_was_never_there_does_nothing() {
    let f = Fixture::new();
    f.idp.users.lock().unwrap().clear();

    f.delete().await.expect("nothing to do");

    assert!(f.steps.take().is_empty());
    assert_eq!(f.phase(), None);
}

/// The links must not outlive the user because the cleanup elsewhere fails, and
/// nobody may hear of the deletion before the links are gone.
#[tokio::test]
async fn a_step_that_fails_stops_the_deletion_and_a_repeated_request_finishes_it() {
    for (n, step) in AFTER_THE_IDP.into_iter().enumerate().take(3) {
        let f = Fixture::new();
        f.steps.break_step(Some(step));

        let err = f.delete().await.expect_err(step);

        assert_deleted_and_unfinished(err, step);
        let expected = [&["begin", "delete"][..], &AFTER_THE_IDP[..n]].concat();
        assert_eq!(f.steps.take(), expected, "{step}");
        f.steps.break_step(None);
        f.delete().await.expect("finished");
        assert_eq!(f.steps.take(), AFTER_THE_IDP, "{step}");
        assert_eq!(f.phase(), Some(Completed), "{step}");
    }
}

/// The answer to whoever has deleted a user and must not think that the user is still
/// there.
#[track_caller]
fn assert_deleted_and_unfinished(err: DomainError, case: &str) {
    assert!(
        matches!(err, DomainError::UserCleanupPending { .. }),
        "{case}: {err:?}"
    );
    let CanonicalError::ServiceUnavailable { ctx, detail, .. } = CanonicalError::from(err) else {
        panic!("{case}: another category");
    };
    let reason = ctx.reason.as_deref();
    assert_eq!(reason, Some("USER_DELETED_CLEANUP_PENDING"), "{case}");
    assert!(detail.contains("has deleted the user"), "{case}: {detail}");
}

/// Waiting does not help against it, so it was a 500, like a user that was not deleted
/// because the provider cannot vouch for the record. The cause is for the operator.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_hook_that_refuses_for_good_does_not_hide_that_the_user_is_deleted() {
    let f = Fixture::new();
    *f.hooks.refuses.lock().unwrap() = Some("no table for grants".to_owned());

    let err = f.delete().await.expect_err("the hook refuses");

    assert!(!err.to_string().contains("grants"), "{err}");
    assert_deleted_and_unfinished(err, "a hook");
    assert!(!f.idp.has(USER));
    assert_eq!(f.phase(), Some(Confirmed));
    logs_assert(|lines| {
        let of_the_cause =
            |line: &&&str| line.contains("ERROR") && line.contains("no table for grants");
        match lines.iter().filter(of_the_cause).count() {
            1 => Ok(()),
            n => Err(format!("{n} lines: {lines:?}")),
        }
    });

    // Before the deletion the same category still says that nothing was done.
    let f = Fixture::new();
    f.idp.break_reads_of(
        USER,
        Failure::InvalidRecord {
            detail: "no tenant".to_owned(),
        },
    );
    let err = f.delete().await.expect_err("an invalid record");
    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
    assert!(f.idp.has(USER));
}

/// Somebody holds up the changes of the tenant when the provider has answered. The
/// time of the next try is that of the store.
#[tokio::test]
async fn a_confirmation_that_has_to_wait_tells_when_to_come_back() {
    let f = Arc::new(Fixture::new());
    let elsewhere = Arc::clone(&f);
    f.idp.answer_next(None, async move {
        elsewhere.deletions.block(TENANT, true);
    });

    let err = f.delete().await.expect_err("the tenant is busy");

    let DomainError::UserCleanupPending { retry_after, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(*retry_after, Some(Duration::from_secs(10)));
    assert_eq!(CanonicalError::from(err).retry_after_seconds(), Some(10));
}

/// The gateway would end the request without an answer. The client would not know
/// whether the user is deleted, and the answer depends on that.
#[tokio::test(start_paused = true)]
async fn a_request_ends_before_the_gateway_gives_up_and_says_how_far_it_came() {
    use Moment::{After, Before};
    for (step, moment) in [
        ("begin", Before),
        ("begin", After),
        ("delete", Before),
        ("delete", After),
        ("confirmed", Before),
        ("confirmed", After),
        ("hook", Before),
        ("completed", Before),
    ] {
        let case = format!("{moment:?} {step}");
        let f = Fixture::new();
        f.steps.stop_at(step, moment);
        let start = tokio::time::Instant::now();

        let answer = tokio::time::timeout(2 * DELETION_LIMIT, f.delete()).await;

        assert_eq!(start.elapsed(), DELETION_LIMIT, "{case}");
        let answer = answer.expect("an answer");
        match step {
            "begin" => {
                let err = CanonicalError::from(answer.expect_err(&case));
                assert_eq!(err.status_code(), 503, "{case}");
                let detail = err.detail();
                assert!(detail.contains("was not asked"), "{case}: {detail}");
                assert!(f.idp.has(USER), "{case}");
            }
            "delete" => {
                let err = CanonicalError::from(answer.expect_err(&case));
                assert_eq!(err.detail(), OUTCOME_UNKNOWN, "{case}");
            }
            "completed" => answer.expect("nothing is left to do for the caller"),
            _ => assert_deleted_and_unfinished(answer.expect_err(&case), &case),
        }

        // Whatever it was, the sweep ends it.
        f.sweep_later().await;
        let expected = (!f.idp.has(USER)).then_some(Completed);
        assert_eq!(f.phase(), expected, "{case}");
    }
}

/// The provider has refused, and only the record cannot be removed in time.
#[tokio::test(start_paused = true)]
async fn a_refusal_is_answered_in_time_although_the_record_stays() {
    let f = Fixture::new();
    f.idp.fail_next(rejected());
    f.steps.stop_at("refused", Moment::Before);
    let start = tokio::time::Instant::now();

    let err = f.delete().await.expect_err("refused");

    assert_eq!(start.elapsed(), DELETION_LIMIT);
    assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
}

#[tokio::test]
async fn a_deletion_that_cannot_be_marked_completed_is_done_all_the_same() {
    let f = Fixture::new();
    f.steps.break_step(Some("completed"));

    f.delete().await.expect("everything has happened");

    assert_eq!(f.phase(), Some(Confirmed));
    f.steps.break_step(None);
    f.steps.take();
    f.sweep_later().await;
    assert_eq!(f.steps.take(), ["resource_group", "hook", "completed"]);
    assert_eq!(f.phase(), Some(Completed));
}

// ── Two attempts ─────────────────────────────────────────────────────

/// Two administrators delete the same user. The second request has finished when
/// the first one hears from the provider. The hooks were told already, and a
/// hook that fails now must not make the deletion unfinished again.
#[tokio::test]
async fn a_request_that_comes_second_repeats_nothing() {
    let f = Arc::new(Fixture::new());
    let elsewhere = Arc::clone(&f);
    f.idp.answer_next(None, async move {
        elsewhere.delete().await.expect("deleted");
        elsewhere.steps.break_step(Some("hook"));
    });

    f.delete().await.expect("the user is deleted");

    let finished = [&["begin", "begin", "delete"][..], &AFTER_THE_IDP].concat();
    let expected = [&finished[..], &["delete", "confirmed"]].concat();
    assert_eq!(f.steps.take(), expected);
    assert_eq!(f.phase(), Some(Completed));
}

/// The first attempt is on its way to the provider while another one starts and
/// is refused. Its success comes afterwards.
#[tokio::test]
async fn a_late_success_removes_the_links_although_another_attempt_was_refused() {
    let f = Arc::new(Fixture::new());
    let elsewhere = Arc::clone(&f);
    f.idp.answer_next(None, async move {
        elsewhere.idp.fail_next(rejected());
        elsewhere.delete().await.expect_err("refused");
        assert_eq!(elsewhere.phase(), None, "nothing is recorded any more");
    });

    f.delete().await.expect("deleted");

    let refused = ["begin", "begin", "delete", "refused", "delete"];
    assert_eq!(f.steps.take(), [&refused[..], &AFTER_THE_IDP].concat());
    assert_eq!(f.phase(), Some(Completed));
}

#[tokio::test]
async fn a_late_refusal_leaves_the_record_of_a_later_attempt() {
    let f = Arc::new(Fixture::new());
    let elsewhere = Arc::clone(&f);
    f.idp.answer_next(Some(rejected()), async move {
        elsewhere.idp.fail_next(unavailable());
        elsewhere.delete().await.expect_err("unknown");
    });

    f.delete().await.expect_err("refused");

    assert_eq!(
        f.phase(),
        Some(Pending),
        "the later attempt can still succeed"
    );
}

// ── Interruptions ────────────────────────────────────────────────────

/// The process ends before and after each step. Whatever the state is, a
/// repeated request ends the deletion with the same result.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_repeated_request_finishes_what_an_interruption_left() {
    for_every_interruption(|f, at| async move {
        f.delete().await.expect("finished");

        assert!(!f.idp.has(USER), "{at}");
        assert_eq!(f.phase(), Some(Completed), "{at}");
        f
    })
    .await;
    logs_assert(one_line_for_each_deleted_user);
}

/// Nobody repeats the request. If the provider has deleted the user, the sweep
/// does the rest. If not, it forgets the deletion, and the user stays.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_sweep_settles_what_an_interruption_left() {
    for_every_interruption(|f, at| async move {
        let gone = !f.idp.has(USER);
        let unfinished = f.phase() != Some(Completed);

        f.sweep_later().await;

        assert_eq!(f.idp.has(USER), !gone, "{at}: the sweep deletes nobody");
        let expected = (gone && unfinished).then_some(Completed);
        assert_eq!(f.phase(), expected, "{at}");
        f
    })
    .await;
    logs_assert(one_line_for_each_deleted_user);
}

/// The marks that [`for_every_interruption`] leaves in the log at the end of a
/// case.
const GONE: &str = "the user is gone";
const STAYS: &str = "the user stays";

const CONFIRMED: &str = "event=\"user_deprovision_confirmed\"";
const ENDED: &str = "event=\"user_deprovisioned\"";

fn count(lines: &[&str], event: &str) -> usize {
    let of_the_event = |line: &&&str| line.contains("am.events") && line.contains(event);
    lines.iter().filter(of_the_event).count()
}

/// Whoever stores that the provider has confirmed the deletion writes it, and so
/// does whoever ends the deletion. Nobody else does.
fn one_line_for_each_deleted_user(lines: &[&str]) -> Result<(), String> {
    let (mut begin, mut cases) = (0, 0);
    for (end, line) in lines.iter().enumerate() {
        let expected = match line {
            line if line.contains(GONE) => 1,
            line if line.contains(STAYS) => 0,
            _ => continue,
        };
        for event in [CONFIRMED, ENDED] {
            let written = count(&lines[begin..end], event);
            if written != expected {
                return Err(format!("{written} of {event}, not {expected}: {line}"));
            }
        }
        begin = end;
        cases += 1;
    }
    if cases == 12 {
        Ok(())
    } else {
        Err(format!("{cases} cases"))
    }
}

const WITHDRAWN: &str = "event=\"user_deprovision_withdrawn\"";

/// The one line about `event`, which must have `parts` and not `absent`.
fn one_line(lines: &[&str], event: &str, parts: &[&str], absent: &str) -> Result<(), String> {
    let of_the_event = lines.iter().filter(|line| line.contains(event));
    match of_the_event.collect::<Vec<_>>()[..] {
        [line] if parts.iter().all(|part| line.contains(part)) && !line.contains(absent) => Ok(()),
        ref lines => Err(format!("one {event} with {parts:?}, got {lines:?}")),
    }
}

/// The caller goes away at some step, and the sweep goes on. Every line that comes
/// from then on still says who has asked for the deletion, and in which request. So do
/// the events about the groups of the user.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_log_names_the_person_whatever_the_sweep_has_to_do() {
    let person = format!("actor_uuid={}", ctx().subject_id());
    let by = [&*person, "correlation_id=\"req-42\""];
    for (step, moment, events) in [
        ("delete", Moment::After, &[CONFIRMED, ENDED][..]),
        ("hook", Moment::Before, &[CONFIRMED, ENDED]),
        ("delete", Moment::Before, &[WITHDRAWN]),
    ] {
        let case = format!("case {moment:?} {step}");
        tracing::info!("{case}");
        let f = Fixture::new();
        f.steps.stop_at(step, moment);
        let request = toolkit::api::with_request_id(Some("req-42".to_owned()), f.delete());
        tokio::select! {
            ended = request => panic!("not interrupted, {ended:?}"),
            () = f.steps.stopped() => {}
        }

        f.sweep_later().await;

        for by in f.deletions.confirmed_by() {
            let by = by.expect("somebody has asked for it");
            assert_eq!(by, requested_by(), "{case}");
        }
        logs_assert(|lines| {
            let begin = lines.iter().position(|line| line.contains(&case));
            let lines = &lines[begin.ok_or("no mark")?..];
            let mut each = events.iter();
            each.try_for_each(|event| one_line(lines, event, &by, "actor=\"system\""))
        });
    }
}

/// What the record has about a request of [`ctx`] with the id `req-42`.
fn requested_by() -> RequestedBy {
    RequestedBy {
        actor: (&ctx()).into(),
        correlation_id: Some("req-42".to_owned()),
    }
}

/// A replica of an earlier release has begun the deletion.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_log_says_system_when_the_record_names_nobody() {
    let f = Fixture::new();
    f.idp.users.lock().unwrap().clear();
    f.deletions.insert(TENANT, USER, Pending);

    f.sweep_later().await;

    assert_eq!(f.deletions.confirmed_by(), [None]);
    logs_assert(|lines| {
        for event in [CONFIRMED, ENDED] {
            one_line(lines, event, &["actor=\"system\""], "actor_uuid")?;
        }
        Ok(())
    });
}

/// The administrator repeats the request while the sweep tells the hooks, and
/// comes to the end first.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_sweep_does_not_count_a_deletion_that_a_request_has_ended() {
    let f = Arc::new(Fixture::new());
    f.idp.users.lock().unwrap().clear();
    f.deletions.insert(TENANT, USER, Confirmed);
    let elsewhere = Arc::clone(&f);
    let request = async move { elsewhere.delete().await.expect("finished") };
    *f.hooks.meanwhile.lock().unwrap() = Some(Box::pin(request));

    f.sweep_later().await;

    assert_eq!(f.phase(), Some(Completed));
    let superseded = HashMap::from([(UserDeletionSweepOutcome::Superseded, 1)]);
    assert_eq!(f.swept(), superseded);
    logs_assert(|lines| match count(lines, ENDED) {
        1 => Ok(()),
        n => Err(format!("{n} lines")),
    });
}

/// The user is gone, and only the last write fails. The caller hears that the
/// user is deleted. The deletion itself ends with the sweep, which writes the
/// line.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_deletion_whose_last_write_fails_has_one_line_from_the_sweep() {
    let f = Fixture::new();
    f.steps.break_step(Some("completed"));
    f.delete().await.expect("the user is deleted");
    f.steps.break_step(None);
    logs_assert(|lines| match count(lines, ENDED) {
        0 => Ok(()),
        n => Err(format!("{n} lines, and the deletion is not over")),
    });

    f.sweep_later().await;

    assert_eq!(f.phase(), Some(Completed));
    logs_assert(|lines| match count(lines, ENDED) {
        1 => Ok(()),
        n => Err(format!("{n} lines: {lines:?}")),
    });
}

async fn for_every_interruption<F: Future<Output = Fixture>>(
    finish: impl Fn(Fixture, String) -> F,
) {
    for step in [&["begin", "delete"][..], &AFTER_THE_IDP].concat() {
        for moment in [Moment::Before, Moment::After] {
            let at = format!("{moment:?} {step}");
            let f = Fixture::new();
            f.steps.stop_at(step, moment);
            tokio::select! {
                ended = f.delete() => panic!("{at}: not interrupted, {ended:?}"),
                () = f.steps.stopped() => {}
            }

            let f = finish(f, at.clone()).await;

            let steps = f.steps.take();
            let first = |wanted| steps.iter().position(|step| *step == wanted);
            let after: Vec<_> = AFTER_THE_IDP.into_iter().filter_map(first).collect();
            let expected = if f.idp.has(USER) {
                0
            } else {
                AFTER_THE_IDP.len()
            };
            assert_eq!(after.len(), expected, "{at}: {steps:?}");
            assert!(after.is_sorted(), "{at}: {steps:?}");
            let end = if f.idp.has(USER) { STAYS } else { GONE };
            tracing::info!("{end}: {at}");
        }
    }
}

// ── The sweep ────────────────────────────────────────────────────────

#[tokio::test]
async fn the_sweep_waits_until_a_deletion_has_stood_still_for_five_minutes() {
    for gone in [false, true] {
        let f = Fixture::new();
        f.idp.fail_next(unavailable());
        f.delete().await.expect_err("unknown");
        if gone {
            f.idp.users.lock().unwrap().clear();
        }
        f.steps.take();
        f.idp.take_reads();

        f.deletions.pass(JUST_BEFORE);
        f.sweep().await;
        assert!(
            f.idp.take_reads().is_empty(),
            "the last attempt may still run"
        );
        assert_eq!(f.phase(), Some(Pending));

        f.deletions.pass(Duration::from_secs(1));
        f.sweep().await;
        assert_eq!(f.idp.take_reads(), [(USER, AM_SYSTEM_ACTOR_UUID)]);
        let (steps, phase, outcome) = if gone {
            (
                &AFTER_THE_IDP[..],
                Some(Completed),
                UserDeletionSweepOutcome::Finished,
            )
        } else {
            (
                &["not_deleted"][..],
                None,
                UserDeletionSweepOutcome::Withdrawn,
            )
        };
        assert_eq!(f.steps.take(), steps);
        assert_eq!(f.phase(), phase);
        assert_eq!(f.swept(), HashMap::from([(outcome, 1)]));
        if gone {
            let [Some(by)] = &f.deletions.confirmed_by()[..] else {
                panic!("the record names who asked for it");
            };
            assert_eq!(by.actor.subject_id, ctx().subject_id());
            // The rights are those of AM all the same: there is no caller.
            assert_eq!(*f.hooks.told_by.lock().unwrap(), [AM_SYSTEM_ACTOR_UUID]);
        }
    }
}

/// After an outage of the provider most of the deletions belong to the same tenant.
#[tokio::test]
async fn the_sweep_resolves_a_tenant_once_in_a_pass() {
    use types_registry_sdk::testing_platform::Call;
    let f = Fixture::new();
    f.idp.users.lock().unwrap().clear();
    for user in 0x10..0x20 {
        f.deletions.insert(TENANT, Uuid::from_u128(user), Pending);
    }

    f.sweep_later().await;

    assert_eq!(f.registry.platform_calls(Call::BatchResolve), 1);
    let finished = HashMap::from([(UserDeletionSweepOutcome::Finished, 16)]);
    assert_eq!(f.swept(), finished);
}

/// Nobody asks the sweep, so it does not read the registry for a caller.
#[tokio::test]
async fn the_sweep_resolves_the_tenant_type_for_am_itself() {
    use types_registry_sdk::testing_platform::Call;
    let f = Fixture::new();
    f.deletions.insert(TENANT, USER, Pending);

    f.sweep_later().await;

    assert_eq!(f.registry.platform_calls(Call::BatchResolve), 1);
    assert_eq!(f.registry.calls(Call::BatchResolve), 1, "there is no other");
}

/// Only "not found" means that the user is gone. An outage passes. The other
/// failures are there again next time, until somebody has repaired something.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_failed_read_settles_nothing() {
    let detail = || "for alice@example.com".to_owned();
    let failures = [
        unavailable(),
        rejected(),
        Failure::InvalidRecord { detail: detail() },
        Failure::UnsupportedOperation { detail: detail() },
    ];
    for failure in failures {
        let f = Fixture::new();
        f.idp.users.lock().unwrap().clear();
        f.deletions.insert(TENANT, USER, Pending);
        f.idp.break_reads_of(USER, failure.clone());

        f.sweep_later().await;

        assert_eq!(f.steps.take(), ["postpone"], "{failure:?}");
        assert_eq!(f.phase(), Some(Pending), "{failure:?}");
        let outcome = match failure {
            Failure::Unavailable { .. } => UserDeletionSweepOutcome::Undecided,
            _ => UserDeletionSweepOutcome::Broken,
        };
        let reason = failure.as_metric_label();
        assert_eq!(f.swept(), HashMap::from([(outcome, 1)]), "{failure:?}");

        logs_assert(|lines| {
            let named: Vec<_> = lines.iter().filter(|line| line.contains(reason)).collect();
            let level = match outcome {
                UserDeletionSweepOutcome::Broken => "ERROR",
                _ => "WARN",
            };
            match named[..] {
                [line] if line.contains(level) => Ok(()),
                _ => Err(format!("one {level} about {reason}, got {named:?}")),
            }
        });

        f.idp.unreadable.lock().unwrap().clear();
        f.sweep_later().await;
        assert_eq!(f.phase(), Some(Completed), "{failure:?}");
    }
    assert!(!logs_contain("alice"), "the text of the provider");
}

/// A policy that forbids the cleanup is there again in every pass. As a warning about
/// an outage nobody would look at it. For the caller of a request the user is deleted
/// either way.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_cleanup_that_resource_group_refuses_is_an_error_and_no_outage() {
    let internal = || CanonicalError::internal("a defect").create();
    let outage = || CanonicalError::service_unavailable().create();
    let (broken, undecided) = (
        UserDeletionSweepOutcome::Broken,
        UserDeletionSweepOutcome::Undecided,
    );
    for (error, outcome, level) in [
        (rg_denied(), broken, "ERROR"),
        (rg_invalid(), broken, "ERROR"),
        (internal(), broken, "ERROR"),
        (outage(), undecided, "WARN"),
    ] {
        for listing in [true, false] {
            let f = Fixture::new();
            if listing {
                f.resource_group.fail_listings(error.clone());
            } else {
                f.resource_group.fail_removals(error.clone());
            }

            let err = f.delete().await.expect_err("the cleanup is not over");
            assert!(
                matches!(err, DomainError::UserCleanupPending { .. }),
                "{err:?}"
            );
            let user = Uuid::new_v4();
            f.deletions.insert(TENANT, user, Confirmed);
            f.sweep_later().await;

            let swept = HashMap::from([(outcome, 2)]);
            assert_eq!(f.swept(), swept, "{error:?}, listing: {listing}");
            assert_eq!(f.phase(), Some(Confirmed), "the sweep goes on with it");
            logs_assert(|lines| {
                // The one of this round.
                let user = user.to_string();
                let about = |line: &&&str| {
                    line.contains("am.lifecycle") && line.contains(&format!("user_id={user}"))
                };
                match lines.iter().filter(about).collect::<Vec<_>>()[..] {
                    [line] if line.contains(level) && line.contains("resource-group") => Ok(()),
                    ref other => Err(format!("one {level} for {error:?}, got {other:?}")),
                }
            });
        }
    }
}

/// The tenant was deleted after the pass had read its records. They go with it.
#[tokio::test]
async fn a_tenant_that_is_deleted_during_the_pass_is_no_error() {
    let f = Fixture::in_tenant(TenantStatus::Deleted);
    f.deletions.insert(TENANT, USER, Pending);

    f.sweep_later().await;

    let superseded = HashMap::from([(UserDeletionSweepOutcome::Superseded, 1)]);
    assert_eq!(f.swept(), superseded);
    assert_eq!(f.steps.take(), <[&str; 0]>::default());
}

/// The record is the oldest one, so without a place behind the others every later
/// pass, on every replica, would begin with the panic.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_panic_of_the_provider_concerns_one_deletion_only() {
    let f = Fixture::new();
    let other = Uuid::from_u128(0x2);
    f.idp.users.lock().unwrap().clear();
    f.deletions.insert(TENANT, USER, Pending);
    f.deletions.pass(Duration::from_secs(1));
    f.deletions.insert(TENANT, other, Pending);
    *f.idp.panics_at.lock().unwrap() = Some(USER);

    f.sweep_later().await;

    let expected = [&["postpone"][..], &AFTER_THE_IDP].concat();
    assert_eq!(f.steps.take(), expected);
    assert_eq!(f.phase(), Some(Pending), "a panic is no answer");
    assert_eq!(f.deletions.phase(TENANT, other), Some(Completed));
    let expected = HashMap::from([
        (UserDeletionSweepOutcome::Broken, 1),
        (UserDeletionSweepOutcome::Finished, 1),
    ]);
    assert_eq!(f.swept(), expected);
    logs_assert(|lines| {
        let is_error = |line: &&&str| line.contains("ERROR") && line.contains("panicked");
        match lines.iter().filter(is_error).count() {
            1 => Ok(()),
            n => Err(format!("{n} lines: {lines:?}")),
        }
    });
}

/// "Internal error" would send whoever reads the log nowhere.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_log_says_what_an_internal_error_of_the_sweep_is() {
    let f = Fixture::new();
    f.deletions.insert(TENANT, USER, Confirmed);
    *f.hooks.refuses.lock().unwrap() = Some("this gear has no such table".to_owned());

    f.sweep_later().await;

    let broken = HashMap::from([(UserDeletionSweepOutcome::Broken, 1)]);
    assert_eq!(f.swept(), broken);
    logs_assert(|lines| {
        let is_error =
            |line: &&&str| line.contains("ERROR") && line.contains("this gear has no such table");
        match lines.iter().filter(is_error).count() {
            1 => Ok(()),
            n => Err(format!("{n} lines: {lines:?}")),
        }
    });
}

/// The administrator repeats the request while the sweep asks the provider.
#[tokio::test]
async fn the_sweep_leaves_a_deletion_that_a_request_has_finished() {
    let f = Arc::new(Fixture::new());
    f.idp.users.lock().unwrap().clear();
    f.deletions.insert(TENANT, USER, Pending);
    let elsewhere = Arc::clone(&f);
    let request = async move { elsewhere.delete().await.expect("finished") };
    *f.idp.during_read.lock().unwrap() = Some(Box::pin(request));

    f.sweep_later().await;

    let expected = [&AFTER_THE_IDP[..], &["confirmed"]].concat();
    assert_eq!(f.steps.take(), expected, "the hooks hear of it once");
    let superseded = HashMap::from([(UserDeletionSweepOutcome::Superseded, 1)]);
    assert_eq!(f.swept(), superseded);
}

#[tokio::test]
async fn a_deletion_that_failed_comes_after_the_others() {
    let f = Fixture::new();
    let (failing, waiting) = (USER, Uuid::from_u128(0x2));
    f.deletions.insert(TENANT, failing, Pending);
    f.idp.break_reads_of(failing, unavailable());
    f.deletions.pass(Duration::from_secs(1));
    f.deletions.insert(TENANT, waiting, Pending);
    f.deletions.pass(JUST_BEFORE);
    f.sweep().await;
    let read = |f: &Fixture| -> Vec<_> {
        let reads = f.idp.take_reads().into_iter();
        reads.map(|(user, _)| user).collect()
    };
    assert_eq!(read(&f), [failing]);

    f.sweep_later().await;

    assert_eq!(read(&f), [waiting, failing]);
}

/// Somebody holds the write row of a tenant. Each attempt there waits ten seconds,
/// and a pass has 180: the deletions of the other tenants would never get a turn.
#[tokio::test]
async fn a_blocked_tenant_costs_one_attempt_and_goes_behind_the_others() {
    let f = Fixture::new();
    for user in 1..=3 {
        f.deletions.insert(TENANT, Uuid::from_u128(user), Confirmed);
        f.deletions.pass(Duration::from_secs(1));
    }
    f.deletions.insert(ELSEWHERE, USER, Confirmed);
    f.deletions.block(TENANT, true);

    f.sweep_later().await;

    let one = ["resource_group", "hook"];
    let all_behind = ["postpone"; 3];
    let expected = [&one[..], &all_behind, &one, &["completed"]].concat();
    assert_eq!(f.steps.take(), expected);
    assert_eq!(f.deletions.phase(ELSEWHERE, USER), Some(Completed));
    let expected = HashMap::from([
        (UserDeletionSweepOutcome::Undecided, 1),
        (UserDeletionSweepOutcome::Finished, 1),
    ]);
    assert_eq!(f.swept(), expected);

    f.deletions.block(TENANT, false);
    f.sweep_later().await;
    let expected = HashMap::from([
        (UserDeletionSweepOutcome::Finished, 3),
        (UserDeletionSweepOutcome::Expired, 1),
    ]);
    assert_eq!(f.swept(), expected, "the next pass");
}

/// The hook of a gear is down. The deletion never expires, and every later pass
/// tries again without asking the provider.
#[tokio::test]
async fn a_confirmed_deletion_is_repeated_until_every_hook_has_succeeded() {
    let f = Fixture::new();
    f.idp.users.lock().unwrap().clear();
    f.deletions.insert(TENANT, USER, Confirmed);
    for broken in ["resource_group", "hook", "completed"] {
        f.steps.break_step(Some(broken));
        f.sweep_later().await;
        assert_eq!(f.phase(), Some(Confirmed), "{broken}");
        assert_eq!(f.steps.take().last(), Some(&"postpone"), "{broken}");
    }
    f.steps.break_step(None);

    f.sweep_later().await;

    assert_eq!(f.steps.take(), ["resource_group", "hook", "completed"]);
    assert_eq!(f.phase(), Some(Completed));
    assert!(f.idp.take_reads().is_empty(), "the answer is known");
    let expected = HashMap::from([
        (UserDeletionSweepOutcome::Undecided, 3),
        (UserDeletionSweepOutcome::Finished, 1),
    ]);
    assert_eq!(f.swept(), expected);
}

/// The hook of a gear needs so much time that the confirmed deletions use up the
/// whole pass, and the next passes too.
#[tokio::test(start_paused = true)]
async fn slow_hooks_do_not_hold_up_the_pending_deletions() {
    let f = Fixture::new();
    *f.hooks.takes.lock().unwrap() = Duration::from_secs(30);
    f.idp.users.lock().unwrap().clear();
    f.deletions.insert(TENANT, USER, Pending);
    for user in 0x10..0x20 {
        f.deletions.insert(TENANT, Uuid::from_u128(user), Confirmed);
    }
    let began = tokio::time::Instant::now();

    f.sweep_later().await;

    assert_eq!(began.elapsed(), PASS, "there was more to do");
    let left = f.deletions.backlog().await.expect("count");
    assert!(left.confirmed > 10, "{left:?}");
    assert_eq!(f.phase(), Some(Completed), "it had its turn");
}

#[tokio::test]
async fn a_finished_deletion_expires_five_minutes_after_its_confirmation() {
    let f = Fixture::new();
    f.delete().await.expect("deleted");

    f.deletions.pass(JUST_BEFORE);
    f.sweep().await;
    assert_eq!(f.phase(), Some(Completed));

    f.deletions.pass(Duration::from_secs(1));
    f.sweep().await;
    assert_eq!(f.phase(), None);
    let expired = HashMap::from([(UserDeletionSweepOutcome::Expired, 1)]);
    assert_eq!(f.swept(), expired);
}

#[tokio::test]
async fn a_deletion_in_a_suspended_tenant_is_finished_and_one_in_a_deleted_tenant_is_not() {
    for (status, finished) in [
        (TenantStatus::Suspended, true),
        (TenantStatus::Deleted, false),
    ] {
        let f = Fixture::in_tenant(status);
        f.idp.users.lock().unwrap().clear();
        f.deletions.insert(TENANT, USER, Pending);

        f.sweep_later().await;

        let phase = if finished { Completed } else { Pending };
        assert_eq!(f.phase(), Some(phase), "{status:?}");
        assert_eq!(
            f.idp.take_reads().len(),
            usize::from(finished),
            "{status:?}"
        );
    }
}

/// A provider that never answers must not hold the pass, and the deletions
/// behind it get their turn in the next one.
#[tokio::test(start_paused = true)]
async fn a_pass_ends_at_its_time_limit() {
    let f = Fixture::new();
    let other = Uuid::from_u128(0x2);
    f.deletions.insert(TENANT, USER, Pending);
    f.deletions.insert(TENANT, other, Pending);
    *f.idp.silent.lock().unwrap() = true;

    f.sweep_later().await;

    assert_eq!(f.idp.take_reads().len(), 1, "no other deletion was started");
    assert_eq!(f.steps.take(), ["postpone"]);
    *f.idp.silent.lock().unwrap() = false;
    f.sweep().await;
    assert_eq!(f.idp.take_reads(), [(other, AM_SYSTEM_ACTOR_UUID)]);
}

#[tokio::test]
async fn the_backlog_is_reported_by_phase_and_age() {
    let f = Fixture::new();
    f.sweep.report().await;
    let none = HashMap::from([("pending", 0), ("confirmed", 0), ("completed", 0)]);
    assert_eq!(*f.metrics.phases.lock().unwrap(), none);
    assert_eq!(*f.metrics.oldest.lock().unwrap(), Some(Duration::ZERO));

    for (user, phase) in [(1, Pending), (2, Pending), (3, Confirmed), (4, Completed)] {
        f.deletions.insert(TENANT, Uuid::from_u128(user), phase);
    }
    f.sweep.report().await;

    let some = HashMap::from([("pending", 2), ("confirmed", 1), ("completed", 1)]);
    assert_eq!(*f.metrics.phases.lock().unwrap(), some);
    let oldest = f.metrics.oldest.lock().unwrap().expect("reported");
    assert!(
        oldest > Duration::from_secs(3600),
        "since the epoch: {oldest:?}"
    );
}

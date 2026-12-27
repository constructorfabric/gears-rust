#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management_sdk::{
    AssignmentPolicy, BlockingAssignments, MemberAddition, UserGroupGrantGuard,
    UserGroupGrantGuardError, UserGroupGrantGuardSpecV1, UserGroupGrantGuardUnavailable,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_security::SecurityContext;
use types_registry_sdk::GtsInstanceId;
use uuid::Uuid;

use super::PublishedGrantGuard;
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{
    DependencyMetricsPort, DependencyOp, DependencyOutcome, DependencyTarget,
};
use crate::domain::user_group::grants::{
    GrantAuthority, GrantMode, GrantModeRecord, GrantModeRepo, GroupRef, StoredGrantMode,
};

const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0xB);
const USER: Uuid = Uuid::from_u128(0xC);
const CALLER: Uuid = Uuid::from_u128(0xD);
const LIMIT: Duration = Duration::from_millis(250);

/// How the guard behaves. The same behavior answers both questions.
#[derive(Clone, Copy, Debug)]
enum Behavior {
    /// Yes to an addition, and no assignment on the group.
    Allow,
    /// Yes to an addition, and an assignment on the group.
    Assigned,
    Refuse,
    /// Refuse with this reason.
    RefuseWith(&'static str),
    Fail,
    /// It would say yes, but one moment after the time limit.
    AnswerLate,
    Panic,
    /// A guard that does not use `async_trait` can panic before it returns a
    /// future.
    PanicAtOnce,
}

struct Guard {
    behavior: Behavior,
    calls: AtomicUsize,
    additions: Mutex<Vec<(Uuid, MemberAddition)>>,
}

impl Guard {
    fn new(behavior: Behavior) -> Arc<Self> {
        Arc::new(Self {
            behavior,
            calls: AtomicUsize::new(0),
            additions: Mutex::default(),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    async fn behave(&self) -> Result<bool, UserGroupGrantGuardError> {
        match self.behavior {
            Behavior::Allow => Ok(false),
            Behavior::Assigned => Ok(true),
            Behavior::Refuse => refusal("ROLE_NOT_ASSIGNABLE"),
            Behavior::RefuseWith(reason) => refusal(reason),
            Behavior::Fail => Err(UserGroupGrantGuardError::Unavailable {
                detail: "secret host".to_owned(),
            }),
            Behavior::AnswerLate => {
                tokio::time::sleep(LIMIT + Duration::from_millis(1)).await;
                Ok(false)
            }
            Behavior::Panic | Behavior::PanicAtOnce => panic!("the guard is broken"),
        }
    }
}

fn refusal(reason: &str) -> Result<bool, UserGroupGrantGuardError> {
    Err(UserGroupGrantGuardError::Refused {
        reason: reason.to_owned(),
        detail: "secret role".to_owned(),
    })
}

type Answer<'a, T, E = UserGroupGrantGuardError> =
    std::pin::Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

// Written without `async_trait` to be able to panic before the future exists.
impl UserGroupGrantGuard for Guard {
    fn check_member_addition<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        ctx: &'life1 SecurityContext,
        addition: &'life2 MemberAddition,
    ) -> Answer<'async_trait, ()>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(!matches!(self.behavior, Behavior::PanicAtOnce), "at once");
        self.additions
            .lock()
            .unwrap()
            .push((ctx.subject_id(), addition.clone()));
        Box::pin(async move { self.behave().await.map(drop) })
    }

    fn has_blocking_assignments<'life0, 'async_trait>(
        &'life0 self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Answer<'async_trait, BlockingAssignments, UserGroupGrantGuardUnavailable>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(!matches!(self.behavior, Behavior::PanicAtOnce), "at once");
        assert_eq!((tenant_id, group_id), (TENANT, GROUP));
        Box::pin(async move {
            match self.behave().await {
                Ok(true) => Ok(BlockingAssignments::Present),
                Ok(false) => Ok(BlockingAssignments::Absent),
                // Nobody can be refused by this question.
                Err(err) => Err(UserGroupGrantGuardUnavailable {
                    detail: err.to_string(),
                }),
            }
        })
    }
}

/// A store with one group.
struct Modes(Mutex<Option<GrantModeRecord>>);

impl Modes {
    fn stored(mode: impl Into<Option<StoredGrantMode>>) -> Self {
        let record = |mode| GrantModeRecord { mode, revision: 1 };
        Self(Mutex::new(mode.into().map(record)))
    }

    fn now(&self) -> Option<StoredGrantMode> {
        self.0.lock().unwrap().map(|record| record.mode)
    }
}

#[async_trait]
impl GrantModeRepo for Modes {
    async fn load(&self) -> Result<Option<GrantModeRecord>, DomainError> {
        Ok(*self.0.lock().unwrap())
    }

    async fn store_first(&self, mode: StoredGrantMode) -> Result<GrantModeRecord, DomainError> {
        let first = GrantModeRecord { mode, revision: 1 };
        Ok(*self.0.lock().unwrap().get_or_insert(first))
    }

    async fn change(
        &self,
        from: GrantModeRecord,
        to: StoredGrantMode,
    ) -> Result<Option<GrantModeRecord>, DomainError> {
        let changed = GrantModeRecord {
            mode: to,
            revision: from.revision + 1,
        };
        Ok(self.0.lock().unwrap().replace(changed).and(Some(changed)))
    }

    async fn groups_after(&self, after: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError> {
        let group = GroupRef {
            tenant_id: TENANT,
            group_id: GROUP,
        };
        Ok(after.map_or_else(|| vec![group], |_| Vec::new()))
    }
}

fn id(name: &str) -> GtsInstanceId {
    UserGroupGrantGuardSpecV1::gts_make_instance_id(&format!("test.pkg._.{name}.v1"))
}

/// What a grant authority publishes.
fn published(name: &str, assignment_policy: AssignmentPolicy) -> (GtsInstanceId, Value) {
    let instance = PluginV1::<UserGroupGrantGuardSpecV1> {
        id: id(name),
        vendor: "test".to_owned(),
        priority: 0,
        properties: UserGroupGrantGuardSpecV1 { assignment_policy },
    };
    (id(name), serde_json::to_value(&instance).unwrap())
}

fn sound(name: &str) -> (GtsInstanceId, Value) {
    published(name, AssignmentPolicy::RosterIndependent)
}

/// What the gear of a grant authority does in its `init`.
fn bind(hub: &ClientHub, name: &str, guard: &Arc<Guard>) {
    let guard: Arc<dyn UserGroupGrantGuard> = Arc::<Guard>::clone(guard);
    hub.register_scoped::<dyn UserGroupGrantGuard>(ClientScope::gts_id(id(name).as_ref()), guard);
}

fn authority(mode: GrantMode, published: Vec<(GtsInstanceId, Value)>) -> PublishedGrantGuard {
    PublishedGrantGuard::new(mode, LIMIT, published)
}

/// An authority that has started in mode `required` with this guard.
async fn required(guard: &Arc<Guard>) -> PublishedGrantGuard {
    let hub = ClientHub::new();
    bind(&hub, "guard", guard);
    let authority = authority(GrantMode::Required, vec![sound("guard")]);
    authority
        .start(&hub, &Modes::stored(None), &CancellationToken::new())
        .await
        .expect("start");
    authority
}

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(CALLER)
        .subject_tenant_id(TENANT)
        .build()
        .unwrap()
}

async fn add(authority: &PublishedGrantGuard) -> Result<(), DomainError> {
    authority.admit_addition(&ctx(), TENANT, GROUP, USER).await
}

#[track_caller]
fn assert_unavailable(err: &DomainError) {
    let DomainError::ServiceUnavailable { detail, .. } = err else {
        panic!("expected ServiceUnavailable, got {err:?}");
    };
    // The client gets this text.
    assert!(!detail.contains("secret"), "{detail}");
}

// ── startup in mode `required` ───────────────────────────────────────

/// Start in mode `required` on a fresh database and return the message of the
/// failure. A failed start must store nothing and permit nothing.
async fn refused_start(hub: &ClientHub, published: Vec<(GtsInstanceId, Value)>) -> String {
    let modes = Modes::stored(None);
    let authority = authority(GrantMode::Required, published);

    let err = authority
        .start(hub, &modes, &CancellationToken::new())
        .await
        .expect_err("the start is refused");

    assert_eq!(modes.now(), None, "nothing is stored");
    assert_eq!(authority.mode(), GrantMode::Required, "no fallback");
    assert_unavailable(&add(&authority).await.expect_err("no permission"));
    format!("{err:#}")
}

#[tokio::test]
async fn required_starts_with_one_bound_roster_independent_guard() {
    let modes = Modes::stored(None);
    let hub = ClientHub::new();
    let guard = Guard::new(Behavior::Allow);
    bind(&hub, "guard", &guard);
    let authority = authority(GrantMode::Required, vec![sound("guard")]);

    authority
        .start(&hub, &modes, &CancellationToken::new())
        .await
        .expect("start");

    assert_eq!(modes.now(), Some(StoredGrantMode::Required));
    assert_eq!(authority.mode(), GrantMode::Required);
    assert_eq!(guard.calls(), 0, "a start asks nothing");
    authority.demand_accepted().expect("the check has passed");
    add(&authority).await.expect("allowed");
    assert_eq!(guard.calls(), 1);
}

#[tokio::test]
async fn required_does_not_start_without_a_guard() {
    let message = refused_start(&ClientHub::new(), Vec::new()).await;

    assert!(message.contains("no grant guard is published"), "{message}");
}

#[tokio::test]
async fn required_does_not_start_with_two_guards() {
    let hub = ClientHub::new();
    for name in ["guard_a", "guard_b"] {
        bind(&hub, name, &Guard::new(Behavior::Allow));
    }

    let message = refused_start(&hub, vec![sound("guard_a"), sound("guard_b")]).await;

    for expected in ["2 grant guards", "guard_a", "guard_b"] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
}

#[tokio::test]
async fn required_does_not_start_with_a_guard_that_has_no_client() {
    let message = refused_start(&ClientHub::new(), vec![sound("guard")]).await;

    for expected in ["no client", id("guard").as_ref()] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
}

/// Start in mode `required` with a bound guard whose document was changed.
async fn refused_document(change: impl FnOnce(&mut Value)) -> String {
    let hub = ClientHub::new();
    bind(&hub, "guard", &Guard::new(Behavior::Allow));
    let (id, mut document) = sound("guard");
    change(&mut document);
    let message = refused_start(&hub, vec![(id.clone(), document)]).await;
    assert!(message.contains(id.as_ref()), "{message}");
    message
}

#[tokio::test]
async fn required_does_not_start_with_a_missing_policy() {
    let message = refused_document(|document| document["properties"] = json!({})).await;

    assert!(
        message.contains("missing field `assignment_policy`"),
        "{message}"
    );
}

#[tokio::test]
async fn required_does_not_start_with_an_unknown_policy() {
    let message = refused_document(|document| {
        document["properties"]["assignment_policy"] = json!("sometimes");
    })
    .await;

    assert!(message.contains("unknown variant `sometimes`"), "{message}");
}

#[tokio::test]
async fn required_does_not_start_with_a_roster_dependent_policy() {
    let message = refused_document(|document| {
        document["properties"]["assignment_policy"] = json!("roster_dependent");
    })
    .await;

    assert!(message.contains("roster"), "{message}");
}

// ── startup in mode `disabled` ───────────────────────────────────────

#[tokio::test]
async fn disabled_never_asks_the_guard() {
    let hub = ClientHub::new();
    let guard = Guard::new(Behavior::Refuse);
    bind(&hub, "guard", &guard);
    for published in [Vec::new(), vec![sound("guard")]] {
        let authority = authority(GrantMode::Disabled, published);
        authority
            .start(
                &hub,
                &Modes::stored(StoredGrantMode::Disabled),
                &CancellationToken::new(),
            )
            .await
            .expect("start");

        add(&authority).await.expect("allowed without a question");
        let blocked = authority.blocks_deletion(TENANT, GROUP).await;

        assert!(!blocked.expect("answered without a question"));
        assert_eq!(authority.mode(), GrantMode::Disabled);
    }
    assert_eq!(guard.calls(), 0);
}

/// The guard plays no part in this mode, so its defects do not matter either.
#[tokio::test]
async fn disabled_starts_whatever_is_published() {
    let dependent = published("other", AssignmentPolicy::RosterDependent);
    for published in [vec![sound("guard")], vec![sound("guard"), dependent]] {
        authority(GrantMode::Disabled, published)
            .start(
                &ClientHub::new(),
                &Modes::stored(StoredGrantMode::Disabled),
                &CancellationToken::new(),
            )
            .await
            .expect("start");
    }
}

/// Whoever installed the guard believes that roles of groups are checked.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_guard_that_is_not_used_is_reported() {
    let modes = Modes::stored(StoredGrantMode::Disabled);
    let start = async |published| {
        let started = authority(GrantMode::Disabled, published);
        let started = started
            .start(&ClientHub::new(), &modes, &CancellationToken::new())
            .await;
        started.expect("start");
    };
    let warnings = |lines: &[&str]| {
        let warnings = lines.iter().filter(|line| line.contains(" WARN "));
        warnings.map(ToString::to_string).collect::<Vec<_>>()
    };

    start(Vec::new()).await;
    logs_assert(|lines| match warnings(lines).as_slice() {
        [] => Ok(()),
        other => Err(format!("nothing to report, got {other:?}")),
    });

    start(vec![sound("guard")]).await;
    logs_assert(|lines| match warnings(lines).as_slice() {
        [line] if line.contains("guard.v1") && line.contains("`disabled`") => Ok(()),
        other => Err(format!("expected one warning, got {other:?}")),
    });
}

// ── the change from `required` to `disabled` ─────────────────────────

async fn switch_off(
    hub: &ClientHub,
    published: Vec<(GtsInstanceId, Value)>,
) -> (Result<(), String>, Option<StoredGrantMode>) {
    let modes = Modes::stored(StoredGrantMode::Required);
    let authority = authority(GrantMode::Disabled, published);
    let started = authority
        .start(hub, &modes, &CancellationToken::new())
        .await;
    if started.is_err() {
        assert_unavailable(&authority.demand_accepted().expect_err("not accepted"));
        assert_unavailable(&add(&authority).await.expect_err("no permission"));
    }
    (started.map_err(|err| format!("{err:#}")), modes.now())
}

#[tokio::test]
async fn grants_are_switched_off_when_the_guard_reports_no_assignment() {
    let hub = ClientHub::new();
    let guard = Guard::new(Behavior::Allow);
    bind(&hub, "guard", &guard);

    let (started, stored) = switch_off(&hub, vec![sound("guard")]).await;

    started.expect("start");
    assert_eq!(stored, Some(StoredGrantMode::Disabled));
    assert_eq!(guard.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn grants_stay_on_unless_the_guard_clearly_reports_no_assignment() {
    for behavior in [
        Behavior::Assigned,
        Behavior::Refuse,
        Behavior::Fail,
        Behavior::AnswerLate,
        Behavior::Panic,
        Behavior::PanicAtOnce,
    ] {
        let hub = ClientHub::new();
        bind(&hub, "guard", &Guard::new(behavior));

        let (started, stored) = switch_off(&hub, vec![sound("guard")]).await;

        let message = started.expect_err("the start is refused");
        assert!(message.contains(&GROUP.to_string()), "{message}");
        assert_eq!(stored, Some(StoredGrantMode::Required), "{behavior:?}");
    }
}

#[tokio::test]
async fn grants_stay_on_without_exactly_one_bound_guard() {
    let hub = ClientHub::new();
    bind(&hub, "guard", &Guard::new(Behavior::Allow));
    for (published, reason) in [
        (Vec::new(), "no grant guard is published"),
        (vec![sound("unbound")], "no client"),
        (vec![sound("guard"), sound("other")], "2 grant guards"),
    ] {
        let (started, stored) = switch_off(&hub, published).await;

        let message = started.expect_err("the start is refused");
        assert!(message.contains(reason), "{reason}: {message}");
        assert_eq!(stored, Some(StoredGrantMode::Required));
    }
}

// ── questions ────────────────────────────────────────────────────────

#[tokio::test]
async fn the_guard_gets_the_caller_and_the_addition() {
    let guard = Guard::new(Behavior::Allow);
    let authority = required(&guard).await;

    add(&authority).await.expect("allowed");

    let additions = guard.additions.lock().unwrap().clone();
    assert_eq!(
        additions,
        [(CALLER, MemberAddition::new(TENANT, GROUP, USER))]
    );
}

#[tokio::test]
async fn a_refusal_carries_the_reason_of_the_guard() {
    let authority = required(&Guard::new(Behavior::Refuse)).await;

    let err = add(&authority).await.expect_err("refused");

    let DomainError::UserGroupGrantRefused { reason, detail } = err else {
        panic!("expected UserGroupGrantRefused, got {err:?}");
    };
    assert_eq!((&*reason, &*detail), ("ROLE_NOT_ASSIGNABLE", "secret role"));
}

/// The reason goes to the client and into the audit line, so the guard cannot
/// put any text there, and no reason that says something else in AM.
#[tracing_test::traced_test]
#[tokio::test]
async fn only_a_reason_in_the_documented_form_is_passed_on() {
    const LONGEST: &str = "A234567890B234567890C234567890D234567890E234567890F234567890_234";
    const TOO_LONG: &str = "A234567890B234567890C234567890D234567890E234567890F234567890_2345";
    assert_eq!((LONGEST.len(), TOO_LONG.len()), (64, 65));
    let reason_for = async |given| {
        let authority = required(&Guard::new(Behavior::RefuseWith(given))).await;
        let err = add(&authority).await.expect_err("refused");
        let DomainError::UserGroupGrantRefused { reason, .. } = err else {
            panic!("expected UserGroupGrantRefused, got {err:?}");
        };
        reason
    };

    for good in ["R", "ROLE_2_NOT_ASSIGNABLE", LONGEST] {
        assert_eq!(reason_for(good).await, good);
    }
    assert!(!logs_contain(" ERROR "));

    let bad = [
        "",
        "role_not_assignable",
        "Role",
        "2_ROLES",
        "_ROLE",
        "ROLE NOT ASSIGNABLE",
        "ROLE-NOT-ASSIGNABLE",
        "R\u{d6}LE",
        "ROLE\nam.events: ok",
        TOO_LONG,
        "CROSS_TENANT_DENIED",
        "GROUP_DELETING",
        "USER_NOT_FOUND",
        "REFUSED_BY_GRANT_AUTHORITY",
        "NATIVE_USER_GROUPS_ENABLED",
    ];
    for bad in bad {
        assert_eq!(
            reason_for(bad).await,
            "REFUSED_BY_GRANT_AUTHORITY",
            "{bad:?}"
        );
    }
    logs_assert(|lines| {
        let errors = lines.iter().filter(|line| line.contains(" ERROR "));
        let errors = errors.count();
        if errors != bad.len() {
            return Err(format!("{errors} errors"));
        }
        let known = ["REFUSED_BY_GRANT_AUTHORITY", "", "Role"];
        let mut unusable = bad.iter().filter(|bad| !known.contains(bad));
        let leak = unusable.find(|bad| lines.iter().any(|line| line.contains(**bad)));
        leak.map_or(Ok(()), |leak| Err(format!("{leak} is in the log")))
    });
}

#[tokio::test(start_paused = true)]
async fn anything_but_an_answer_is_unavailable_and_no_permission() {
    for behavior in [
        Behavior::Fail,
        Behavior::AnswerLate,
        Behavior::Panic,
        Behavior::PanicAtOnce,
    ] {
        let authority = required(&Guard::new(behavior)).await;

        let err = add(&authority)
            .await
            .expect_err(&format!("{behavior:?} is no permission"));
        assert_unavailable(&err);
        let err = authority
            .blocks_deletion(TENANT, GROUP)
            .await
            .expect_err(&format!("{behavior:?} is no answer"));
        assert_unavailable(&err);
    }
}

#[tokio::test]
async fn a_group_with_an_assignment_cannot_be_deleted() {
    for (behavior, blocked) in [(Behavior::Assigned, true), (Behavior::Allow, false)] {
        let authority = required(&Guard::new(behavior)).await;

        let answer = authority.blocks_deletion(TENANT, GROUP).await;

        assert_eq!(answer.expect("answered"), blocked);
    }
}

/// Nobody is refused by this question, so a refusal is not an answer to it.
#[tokio::test]
async fn a_refusal_is_no_answer_about_assignments() {
    let authority = required(&Guard::new(Behavior::Refuse)).await;

    let err = authority
        .blocks_deletion(TENANT, GROUP)
        .await
        .expect_err("no answer");

    assert_unavailable(&err);
}

/// A start that fails at the store must not leave an authority that says yes.
#[tokio::test]
async fn nothing_is_permitted_after_a_start_without_a_store() {
    struct NoStore;

    #[async_trait]
    impl GrantModeRepo for NoStore {
        async fn load(&self) -> Result<Option<GrantModeRecord>, DomainError> {
            Err(DomainError::service_unavailable("no database"))
        }

        async fn store_first(&self, _: StoredGrantMode) -> Result<GrantModeRecord, DomainError> {
            unreachable!("nothing was loaded")
        }

        async fn change(
            &self,
            _: GrantModeRecord,
            _: StoredGrantMode,
        ) -> Result<Option<GrantModeRecord>, DomainError> {
            unreachable!("nothing was loaded")
        }

        async fn groups_after(&self, _: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError> {
            unreachable!("nothing was loaded")
        }
    }

    let hub = ClientHub::new();
    bind(&hub, "guard", &Guard::new(Behavior::Allow));
    for mode in [GrantMode::Required, GrantMode::Disabled] {
        let authority = authority(mode, vec![sound("guard")]);

        let started = authority
            .start(&hub, &NoStore, &CancellationToken::new())
            .await;

        started.expect_err("no database");
        assert_unavailable(&add(&authority).await.expect_err("not started"));
    }
}

/// The labels of every question that was counted.
#[derive(Default)]
struct Counted(Mutex<Vec<[String; 3]>>);

impl DependencyMetricsPort for Counted {
    fn dependency_health(
        &self,
        op: DependencyOp,
        target: DependencyTarget,
        outcome: Option<DependencyOutcome>,
    ) {
        let outcome = outcome.expect("an outcome").as_str();
        let labels = [target.as_str(), op.as_str(), outcome].map(ToOwned::to_owned);
        self.0.lock().unwrap().push(labels);
    }
}

#[tokio::test(start_paused = true)]
async fn every_question_is_counted_with_its_outcome() {
    for (behavior, addition, assignments) in [
        (Behavior::Allow, "success", "success"),
        (Behavior::Assigned, "success", "success"),
        (Behavior::Refuse, "refused", "unavailable"),
        (Behavior::Fail, "unavailable", "unavailable"),
        (Behavior::AnswerLate, "timeout", "timeout"),
        (Behavior::Panic, "panicked", "panicked"),
        (Behavior::PanicAtOnce, "panicked", "panicked"),
    ] {
        let counted = Arc::new(Counted::default());
        let hub = ClientHub::new();
        bind(&hub, "guard", &Guard::new(behavior));
        let authority = authority(GrantMode::Required, vec![sound("guard")])
            .with_metrics(Arc::clone(&counted) as _);
        authority
            .start(&hub, &Modes::stored(None), &CancellationToken::new())
            .await
            .expect("start");

        drop(add(&authority).await);
        drop(authority.blocks_deletion(TENANT, GROUP).await);

        let counted = counted.0.lock().unwrap();
        assert_eq!(
            *counted,
            [
                ["grant_guard", "check_member_addition", addition],
                ["grant_guard", "has_blocking_assignments", assignments],
            ],
            "{behavior:?}"
        );
    }
}

/// A panic is a defect of the guard. A failure or a timeout can be an outage.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_panic_is_logged_as_an_error_and_an_outage_as_a_warning() {
    for behavior in [Behavior::Panic, Behavior::Fail, Behavior::AnswerLate] {
        add(&required(&Guard::new(behavior)).await)
            .await
            .expect_err("no answer");
    }

    logs_assert(|lines| {
        let levels: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("grant guard gave no answer"))
            .map(|line| {
                ["ERROR", "WARN"]
                    .into_iter()
                    .find(|level| line.contains(level))
            })
            .collect();
        if levels == [Some("ERROR"), Some("WARN"), Some("WARN")] {
            Ok(())
        } else {
            Err(format!("got {levels:?}"))
        }
    });
}

#[tokio::test]
async fn nothing_is_permitted_before_the_start() {
    for mode in [GrantMode::Required, GrantMode::Disabled] {
        let authority = authority(mode, vec![sound("guard")]);

        assert_unavailable(&authority.demand_accepted().expect_err("not started"));
        assert_unavailable(&add(&authority).await.expect_err("not started"));
        let err = authority.blocks_deletion(TENANT, GROUP).await;
        assert_unavailable(&err.expect_err("not started"));
    }
}

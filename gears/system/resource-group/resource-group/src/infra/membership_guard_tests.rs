//! Tests for [`super::PublishedMembershipGuards`]: resolution of the
//! published guards from scoped `ClientHub` clients, concurrent consultation,
//! the instance-id order of the outcome, and the fail-closed mapping of every
//! failure class.

#![allow(clippy::expect_used, reason = "test helpers")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use resource_group_sdk::{
    MembershipChange, MembershipGuardError, MembershipGuardSpecV1, MembershipGuardV1,
};
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_security::SecurityContext;
use types_registry_sdk::GtsInstanceId;
use uuid::Uuid;

use super::{GUARD_TIMEOUT, PublishedMembershipGuards};
use crate::domain::error::DomainError;
use crate::domain::membership_guard::MembershipGuardDispatcher;
use crate::domain::metrics::{NoopMetrics, RgMetricsPort};
use crate::infra::metrics::RG_MEMBERSHIP_GUARD_OUTCOMES;
use crate::infra::metrics::harness::MetricsHarness;

type CallLog = Arc<Mutex<Vec<&'static str>>>;

#[derive(Clone)]
enum Behaviour {
    Admit,
    Refuse(&'static str),
    Unavailable,
    Panic,
    /// Never answers; sets the flag when its future is dropped.
    Hang(Arc<AtomicBool>),
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct TestGuard {
    name: &'static str,
    behaviour: Behaviour,
    log: CallLog,
}

#[async_trait]
impl MembershipGuardV1 for TestGuard {
    async fn check(
        &self,
        _ctx: &SecurityContext,
        _change: &MembershipChange,
    ) -> Result<(), MembershipGuardError> {
        self.log.lock().expect("log lock").push(self.name);
        match &self.behaviour {
            Behaviour::Admit => Ok(()),
            Behaviour::Refuse(reason) => Err(MembershipGuardError::Refused {
                reason: (*reason).to_owned(),
                detail: "secret detail".to_owned(),
            }),
            Behaviour::Unavailable => Err(MembershipGuardError::Unavailable {
                detail: "pdp down".to_owned(),
            }),
            Behaviour::Panic => panic!("test guard panics on purpose"),
            Behaviour::Hang(dropped) => {
                let _guard = SetOnDrop(Arc::clone(dropped));
                std::future::pending().await
            }
        }
    }
}

/// The instance id of the guard named `name`. Ids sort by name.
fn instance_id(name: &str) -> GtsInstanceId {
    let (id, _) = PluginV1::<MembershipGuardSpecV1>::build_registration(
        &format!("test.pkg._.{name}.v1"),
        "test",
        0,
    )
    .expect("build_registration succeeds for the marker spec");
    GtsInstanceId::try_new(id.as_ref()).expect("a valid instance id")
}

/// Published and bound guards, resolved as RG's `post_init` does. The guards
/// are given in an order that differs from their instance-id order.
fn resolved_with(guards: Vec<(&'static str, Behaviour)>) -> (PublishedMembershipGuards, CallLog) {
    resolved_with_metrics(guards, Arc::new(NoopMetrics))
}

/// [`resolved_with`], counting every guard's answer in `metrics`.
fn resolved_with_metrics(
    guards: Vec<(&'static str, Behaviour)>,
    metrics: Arc<dyn RgMetricsPort>,
) -> (PublishedMembershipGuards, CallLog) {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = ClientHub::new();
    let mut ids = Vec::new();
    for (name, behaviour) in guards {
        let id = instance_id(name);
        let guard: Arc<dyn MembershipGuardV1> = Arc::new(TestGuard {
            name,
            behaviour,
            log: Arc::clone(&log),
        });
        hub.register_scoped::<dyn MembershipGuardV1>(ClientScope::gts_id(id.as_ref()), guard);
        ids.push(id);
    }
    let guards = PublishedMembershipGuards::new(ids).with_metrics(metrics);
    guards.resolve(&hub).expect("every guard is bound");
    (guards, log)
}

fn add_change() -> MembershipChange {
    MembershipChange::Add {
        tenant_id: Uuid::now_v7(),
        group_id: Uuid::now_v7(),
        group_type: "gts.cf.core.rg.group.v1~x.test.grp.v1~".to_owned(),
        resource_type: "gts.cf.core.am.user.v1~".to_owned(),
        resource_id: Uuid::now_v7().to_string(),
    }
}

/// The guards that were asked, sorted: they run concurrently, so the order
/// they are asked in is not part of the contract.
fn asked(log: &CallLog) -> Vec<&'static str> {
    let mut names = log.lock().expect("log lock").clone();
    names.sort_unstable();
    names
}

async fn check(guards: &PublishedMembershipGuards) -> Result<(), DomainError> {
    guards
        .check(&SecurityContext::anonymous(), &add_change())
        .await
}

#[tokio::test]
async fn no_published_guard_admits_before_and_after_resolution() {
    let guards = PublishedMembershipGuards::new(Vec::new());
    check(&guards).await.expect("nobody to ask");

    guards.resolve(&ClientHub::new()).expect("nothing to bind");
    check(&guards).await.expect("nobody to ask");
}

#[tokio::test]
async fn ids_are_sorted_and_deduplicated() {
    let (alpha, zeta) = (instance_id("alpha"), instance_id("zeta"));
    let guards = PublishedMembershipGuards::new([zeta.clone(), alpha.clone(), zeta.clone()]);

    assert_eq!(guards.ids(), [alpha, zeta]);
}

#[tokio::test]
async fn every_guard_is_consulted() {
    let (guards, log) = resolved_with(vec![
        ("zeta", Behaviour::Admit),
        ("alpha", Behaviour::Admit),
    ]);

    check(&guards).await.expect("both admit");

    assert_eq!(asked(&log), vec!["alpha", "zeta"]);
}

/// Guards run concurrently, so every guard is asked even when one refuses;
/// the outcome is the first refusal in instance-id order, whichever guard
/// answered first.
#[tokio::test]
async fn the_first_refusal_in_instance_id_order_wins() {
    let (guards, log) = resolved_with(vec![
        ("gamma", Behaviour::Refuse("OTHER")),
        ("alpha", Behaviour::Admit),
        ("beta", Behaviour::Refuse("PERMISSION_ESCALATION")),
    ]);

    let err = check(&guards).await.expect_err("a guard refuses");

    match err {
        DomainError::MembershipRefused { reason, detail } => {
            assert_eq!(reason, "PERMISSION_ESCALATION", "beta sorts before gamma");
            assert_eq!(detail, "secret detail");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(asked(&log), vec!["alpha", "beta", "gamma"]);
}

/// The first guard in instance-id order that does not admit decides, whatever
/// the kind of its answer: an earlier guard that cannot decide makes the
/// check unavailable even when a later one refuses.
#[tokio::test]
async fn the_first_guard_that_does_not_admit_decides() {
    let (guards, _) = resolved_with(vec![
        ("beta", Behaviour::Refuse("PERMISSION_ESCALATION")),
        ("alpha", Behaviour::Unavailable),
    ]);

    let err = check(&guards).await.expect_err("fails closed");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_unavailable_guard_fails_closed_as_unavailable() {
    let (guards, _) = resolved_with(vec![("alpha", Behaviour::Unavailable)]);

    let err = check(&guards).await.expect_err("fails closed");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_panicking_guard_is_contained_as_internal() {
    let (guards, log) = resolved_with(vec![
        ("alpha", Behaviour::Panic),
        ("beta", Behaviour::Admit),
    ]);

    let err = check(&guards)
        .await
        .expect_err("the panic surfaces as a failure");

    assert!(matches!(err, DomainError::InternalError), "{err:?}");
    assert_eq!(
        asked(&log),
        vec!["alpha", "beta"],
        "the panic does not stop the other guards"
    );
}

#[tokio::test(start_paused = true)]
async fn a_guard_that_outlives_its_budget_is_cancelled_and_unavailable() {
    let dropped = Arc::new(AtomicBool::new(false));
    let (guards, _) = resolved_with(vec![("alpha", Behaviour::Hang(Arc::clone(&dropped)))]);

    let err = check(&guards)
        .await
        .expect_err("the hung guard fails the check");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "the hung guard's future must be dropped, i.e. cancelled"
    );
}

/// Guards are asked concurrently: however many hang, the check ends after a
/// single guard budget, not one budget per guard.
#[tokio::test(start_paused = true)]
async fn hung_guards_cost_one_budget_together() {
    let (first, second) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (guards, _) = resolved_with(vec![
        ("alpha", Behaviour::Hang(Arc::clone(&first))),
        ("beta", Behaviour::Hang(Arc::clone(&second))),
    ]);

    let started = tokio::time::Instant::now();
    let err = check(&guards).await.expect_err("both hang");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert_eq!(started.elapsed(), GUARD_TIMEOUT);
    assert!(first.load(Ordering::SeqCst) && second.load(Ordering::SeqCst));
}

/// Before RG's `post_init` resolves the published guards none of them can be
/// asked, so a change fails closed rather than being admitted unchecked.
#[tokio::test]
async fn published_guards_not_yet_resolved_fail_unavailable() {
    let guards = PublishedMembershipGuards::new([instance_id("alpha")]);

    let err = check(&guards)
        .await
        .expect_err("an unresolved guard fails the check");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

/// A guard published in this process whose gear did not bind it (or binds it
/// in another process) can never be consulted: resolution, and so start-up,
/// fails, and every later change keeps failing closed.
#[tokio::test]
async fn a_published_guard_without_a_client_fails_resolution() {
    let guards = PublishedMembershipGuards::new([instance_id("missing")]);

    let err = guards
        .resolve(&ClientHub::new())
        .expect_err("no client is bound");

    assert!(
        err.to_string().contains("has no scoped client"),
        "unexpected error: {err}"
    );
    assert!(matches!(
        check(&guards).await,
        Err(DomainError::ServiceUnavailable { .. })
    ));
}

#[tokio::test]
async fn guards_resolve_only_once() {
    let (guards, _) = resolved_with(vec![("alpha", Behaviour::Admit)]);

    guards
        .resolve(&ClientHub::new())
        .expect_err("already resolved");
}

/// Every guard's answer is counted, by guard instance and outcome, including
/// the answers that did not decide the check.
#[tokio::test(start_paused = true)]
async fn every_guard_answer_is_counted() {
    let harness = MetricsHarness::new();
    let (guards, _) = resolved_with_metrics(
        vec![
            ("alpha", Behaviour::Admit),
            ("beta", Behaviour::Refuse("PERMISSION_ESCALATION")),
            ("gamma", Behaviour::Unavailable),
            ("delta", Behaviour::Panic),
            ("epsilon", Behaviour::Hang(Arc::new(AtomicBool::new(false)))),
        ],
        Arc::new(harness.metrics()),
    );

    check(&guards).await.expect_err("beta refuses");

    let mut points = harness.points(RG_MEMBERSHIP_GUARD_OUTCOMES);
    points.sort();
    let mut expected: Vec<_> = [
        ("alpha", "admitted"),
        ("beta", "refused"),
        ("gamma", "unavailable"),
        ("delta", "panicked"),
        ("epsilon", "timed_out"),
    ]
    .into_iter()
    .map(|(name, outcome)| {
        (
            vec![
                ("guard".to_owned(), instance_id(name).as_ref().to_owned()),
                ("outcome".to_owned(), outcome.to_owned()),
            ],
            1,
        )
    })
    .collect();
    expected.sort();
    assert_eq!(points, expected);
}

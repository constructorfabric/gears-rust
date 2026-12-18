//! Tests for the readiness subsystem.

use super::*;
use crate::healthcheck::{Healthcheck, HealthcheckResult, HealthcheckStatus};
use async_trait::async_trait;

/// A healthcheck that always returns a fixed result.
struct StaticCheck {
    name: &'static str,
    result: HealthcheckResult,
}

#[async_trait]
impl Healthcheck for StaticCheck {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn check(&self) -> HealthcheckResult {
        self.result.clone()
    }
}

fn empty_registry() -> Arc<RestHealthcheckRegistry> {
    Arc::new(RestHealthcheckRegistry::new())
}

/// A registry seeded with a single gear healthcheck.
fn registry_with(
    gear: &'static str,
    name: &'static str,
    result: HealthcheckResult,
) -> Arc<RestHealthcheckRegistry> {
    let registry = Arc::new(RestHealthcheckRegistry::new());
    registry.register(gear, Arc::new(StaticCheck { name, result }));
    registry
}

#[tokio::test]
async fn no_deps_no_checks_is_ready() {
    let state = ReadinessState::new(Vec::<String>::new(), empty_registry());

    let report = state.evaluate().await;
    assert!(!report.ready);
    assert_eq!(report.state, ReadinessLifecycle::Starting);

    state.mark_startup_complete();
    let report = state.evaluate().await;
    let health = state.health_report().await;
    assert!(report.ready);
    assert_eq!(report.state, ReadinessLifecycle::Ready);
    assert!(report.unresolved_deps.is_empty());
    assert!(health.components.is_empty());
    assert_eq!(health.status, HealthcheckStatus::Healthy);
}

/// A report started before startup completed may miss a check, so the evaluation
/// that asked for it must not answer ready; the next one may.
#[tokio::test]
async fn startup_completing_during_the_report_is_not_ready_yet() {
    struct CompletesStartup(std::sync::OnceLock<std::sync::Weak<ReadinessState>>);

    #[async_trait]
    impl Healthcheck for CompletesStartup {
        fn name(&self) -> &'static str {
            "completes-startup"
        }
        async fn check(&self) -> HealthcheckResult {
            let state = self.0.get().and_then(std::sync::Weak::upgrade);
            state.expect("state is alive").mark_startup_complete();
            HealthcheckResult::healthy()
        }
    }

    let check = Arc::new(CompletesStartup(std::sync::OnceLock::new()));
    let registry = empty_registry();
    registry.register("gear", check.clone());
    let state = ReadinessState::new(Vec::<String>::new(), registry);
    assert!(check.0.set(Arc::downgrade(&state)).is_ok());

    let report = state.evaluate().await;
    assert!(state.is_startup_complete());
    assert_eq!(report.state, ReadinessLifecycle::Starting);
    assert_eq!(state.evaluate().await.state, ReadinessLifecycle::Ready);
}

#[tokio::test]
async fn unresolved_deps_block_readiness_until_resolved() {
    let state = ReadinessState::new(["billing", "catalog"], empty_registry());

    let report = state.evaluate().await;
    assert!(!report.ready);
    assert_eq!(report.state, ReadinessLifecycle::Starting);
    assert_eq!(report.unresolved_deps, vec!["billing", "catalog"]);

    state.mark_dep_resolved("billing");
    let report = state.evaluate().await;
    assert!(!report.ready);
    assert_eq!(report.unresolved_deps, vec!["catalog"]);

    state.mark_dep_resolved("catalog");
    state.mark_startup_complete();
    let report = state.evaluate().await;
    assert!(report.ready);
    assert!(report.unresolved_deps.is_empty());
}

#[tokio::test]
async fn mark_unknown_dep_is_ignored() {
    let state = ReadinessState::new(["billing"], empty_registry());
    state.mark_dep_resolved("does-not-exist");
    assert!(!state.all_deps_resolved());
    let report = state.evaluate().await;
    assert!(!report.ready);
    assert_eq!(report.unresolved_deps, vec!["billing"]);
}

#[tokio::test]
async fn unhealthy_check_forces_not_ready() {
    let state = ReadinessState::new(
        Vec::<String>::new(),
        registry_with(
            "cache",
            "cache-warm",
            HealthcheckResult::unhealthy("cache cold"),
        ),
    );

    state.mark_startup_complete();
    let report = state.evaluate().await;
    let health = state.health_report().await;
    assert!(!report.ready);
    assert_eq!(report.state, ReadinessLifecycle::Starting);
    assert_eq!(health.status, HealthcheckStatus::Unhealthy);
    assert_eq!(health.components.len(), 1);
    assert_eq!(health.components[0].check, "cache-warm");
}

#[tokio::test]
async fn reported_state_follows_full_readiness_not_just_deps() {
    use crate::runtime::ReportedStateSource;
    use cf_system_sdks::directory::ReportedState;

    let reported = |state| async { ReportedStateSource::Readiness(state).reported_state().await };

    // Deps resolved but a healthcheck is Unhealthy: the directory-reported state
    // MUST be Starting (not Serving), so the edge does not route to a gear that
    // is failing its readiness check (the amended state mapping).
    let unhealthy = ReadinessState::new(
        Vec::<String>::new(),
        registry_with("cache", "cache-warm", HealthcheckResult::unhealthy("cold")),
    );
    unhealthy.mark_startup_complete();
    assert_eq!(reported(unhealthy).await, ReportedState::Starting);

    // All green -> Serving; then draining wins.
    let healthy = ReadinessState::new(Vec::<String>::new(), empty_registry());
    healthy.mark_startup_complete();
    assert_eq!(reported(Arc::clone(&healthy)).await, ReportedState::Serving);
    healthy.set_draining(true);
    assert_eq!(reported(healthy).await, ReportedState::Draining);
}

#[tokio::test]
async fn degraded_check_stays_ready_but_reported() {
    let state = ReadinessState::new(
        Vec::<String>::new(),
        registry_with(
            "indexer",
            "index",
            HealthcheckResult::degraded("rebuilding index"),
        ),
    );

    state.mark_startup_complete();
    let report = state.evaluate().await;
    let health = state.health_report().await;
    assert!(report.ready, "degraded must still be ready (200)");
    assert_eq!(report.state, ReadinessLifecycle::Degraded);
    assert_eq!(health.status, HealthcheckStatus::Degraded);
    assert_eq!(health.components.len(), 1);
    assert_eq!(health.components[0].check, "index");
}

#[tokio::test]
async fn unresolved_dep_beats_healthy_check() {
    let state = ReadinessState::new(
        ["billing"],
        registry_with("gear", "ok", HealthcheckResult::healthy()),
    );
    state.mark_startup_complete();
    let report = state.evaluate().await;
    let health = state.health_report().await;
    assert!(
        !report.ready,
        "an unresolved dep must gate readiness even when checks are healthy"
    );
    assert_eq!(health.status, HealthcheckStatus::Healthy);
}

#[tokio::test]
async fn draining_flips_to_not_ready() {
    let state = ReadinessState::new(Vec::<String>::new(), empty_registry());
    state.mark_startup_complete();
    assert!(state.evaluate().await.ready);

    state.set_draining(true);
    let report = state.evaluate().await;
    assert!(!report.ready);
    assert_eq!(report.state, ReadinessLifecycle::Draining);
}

/// A Profile 2 child given up keeps the process ready, as `degraded`, and
/// the `/readyz` body names it.
#[tokio::test]
async fn a_given_up_child_reports_degraded_and_lists_it() {
    let state = ReadinessState::new(Vec::<String>::new(), empty_registry());
    state.mark_startup_complete();
    state.dependency_checker().mark_child_failed("calculator");

    let report = state.evaluate().await;
    assert!(report.ready);
    assert_eq!(report.state, ReadinessLifecycle::Degraded);
    assert_eq!(report.failed_children, ["calculator".to_owned()]);
    let body = serde_json::to_value(&report).unwrap();
    assert_eq!(body["failed_children"], serde_json::json!(["calculator"]));
}

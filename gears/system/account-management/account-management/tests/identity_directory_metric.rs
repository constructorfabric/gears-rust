//! What the questions of a viewer count.
//!
//! A viewer who may not see something is normal use of the directory, and no attack.
//! So their refusal does not count in `am_cross_tenant_denial_total`, which can raise
//! a security alert. Every read of a user at the identity provider does count, in
//! `am_dependency_health_total`.
//!
//! It is a test binary of its own, because the bridge to the metrics is one for the
//! process. The tests in it take turns for the same reason.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use account_management::domain::metrics::{MetricsFacadeBridge, install_facade_bridge};
use account_management::{AM_CROSS_TENANT_DENIAL, AM_DEPENDENCY_HEALTH, DomainError, MetricKind};
use common::directory::{directory_plugin, errors, is_in_tenant};
use common::groups::Rights;
use common::membership::Members;
use common::{SUSPENDED, ctx_for, mock_policy, setup_sqlite};
use tokio::sync::Mutex;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

/// Counts the samples of the one counter.
#[derive(Default)]
struct Denials(AtomicU64);

impl MetricsFacadeBridge for Denials {
    fn emit(&self, family: &'static str, _: MetricKind, _: &[(&'static str, &str)]) {
        if family == AM_CROSS_TENANT_DENIAL {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn emit_gauge(&self, _: &'static str, _: i64, _: &[(&'static str, &str)]) {}

    fn emit_histogram(&self, _: &'static str, _: f64, _: &[(&'static str, &str)]) {}
}

/// Whoever has it owns the bridge.
static BRIDGE: Mutex<()> = Mutex::const_new(());

/// Keeps the labels of every read of a user.
#[derive(Default)]
struct UserReads(std::sync::Mutex<Vec<String>>);

impl MetricsFacadeBridge for UserReads {
    fn emit(&self, family: &'static str, _: MetricKind, labels: &[(&'static str, &str)]) {
        if family == AM_DEPENDENCY_HEALTH && labels.contains(&("op", "get_user")) {
            let labels = labels.iter().map(|(name, value)| format!("{name}={value}"));
            let labels: Vec<_> = labels.collect();
            self.0.lock().unwrap().push(labels.join(" "));
        }
    }

    fn emit_gauge(&self, _: &'static str, _: i64, _: &[(&'static str, &str)]) {}

    fn emit_histogram(&self, _: &'static str, _: f64, _: &[(&'static str, &str)]) {}
}

/// Deletions, new members and the sweep depend on this read. That there is no such
/// user is an answer, and no failure of the provider.
#[tokio::test]
async fn every_read_of_a_user_is_counted_with_its_outcome() {
    let _turn = BRIDGE.lock().await;
    let reads = Arc::new(UserReads::default());
    install_facade_bridge(Arc::clone(&reads) as _);
    let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
    let plugin = directory_plugin(&m.harness, &m.idp, mock_policy());
    let ask = async |user| {
        let answer = is_in_tenant(&plugin, ctx_for(m.tenant), m.tenant, user);
        answer.await.ok()
    };

    assert_eq!(ask(m.user()).await, Some(true));
    assert_eq!(ask(Uuid::new_v4()).await, Some(false));
    m.idp.set_down(true);
    assert_eq!(ask(m.user()).await, None);

    let reads = reads.0.lock().unwrap();
    let of = |outcome| format!("target=idp op=get_user outcome={outcome}");
    assert_eq!(*reads, [of("success"), of("success"), of("unavailable")]);
}

#[tokio::test]
async fn a_refused_viewer_is_no_cross_tenant_denial() {
    let _turn = BRIDGE.lock().await;
    let denials = Arc::new(Denials::default());
    install_facade_bridge(Arc::clone(&denials) as _);
    let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
    let viewer = ctx_for(m.tenant);
    let without_rights = directory_plugin(&m.harness, &m.idp, Arc::new(Rights::default()));
    let of_the_tree = directory_plugin(&m.harness, &m.idp, mock_policy());
    m.set_status(m.child, SUSPENDED).await;

    let mut refusals = errors(&without_rights, &viewer, m.tenant).await;
    for tenant in [Uuid::new_v4(), m.child] {
        refusals.extend(errors(&of_the_tree, &viewer, tenant).await);
    }

    // The same for every reason, every tenant, every question and every id.
    assert_eq!(refusals.len(), 9);
    for refusal in &refusals {
        assert_eq!(refusal.status_code(), 403, "{refusal:?}");
        assert_eq!(format!("{refusal:?}"), format!("{:?}", refusals[0]));
    }
    assert_eq!(denials.0.load(Ordering::SeqCst), 0);

    // The refusal of a route does count.
    let of_a_route = CanonicalError::from(DomainError::CrossTenantDenied { cause: None });
    assert_eq!(of_a_route.status_code(), 403);
    assert_eq!(denials.0.load(Ordering::SeqCst), 1);
}

//! A subtree subscription at the domain level, over `SQLite`: which changes
//! reach it and which tenant its state is answered for, what a later change
//! from above does to a state an earlier one left below, which registrations
//! overlap, and how a report and the activation read find its states.
//!
//! The tree is the harness's: `root` over `a` and `c`, `a` over `b` and the
//! standalone `s`.

use std::sync::Arc;

use serde_json::{Value, json};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use crate::domain::activation::recorder::Transition;
use crate::domain::activation::{
    ActivationPublisher, ActivationRecorder, ActivationRepository, ActivationState,
    ActivationStatus, BackResponse, ChangeOutcome, InstanceKey, NoNotifyMetrics, ReadGate,
    RecordedChange, ReportResult, SubscriberTenant, Subscription, SubscriptionManager,
    SubscriptionMode, tenant_text,
};
use crate::domain::declaration::{Declaration, DeclarationRepository};
use crate::domain::error::DomainError;
use crate::domain::resolution::scope_class;
use crate::domain::value::ValueRepository;
use crate::infra::storage::access_repo::AccessRepo;
use crate::infra::storage::activation_repo::ActivationRepo;
use crate::infra::storage::audit_store::AuditStore;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::test_support::{FakeReadGate, ResolutionHarness};

type Publisher = ActivationPublisher<DeclarationRepo, ValueRepo, AccessRepo, ActivationRepo>;
type Manager = SubscriptionManager<DeclarationRepo, ValueRepo, AccessRepo, ActivationRepo>;
type Recorder = ActivationRecorder<ActivationRepo, AuditStore>;

/// The subscriber every instance of these tests belongs to: one gear.
const GEAR: Uuid = Uuid::from_u128(0x6ea4);

struct Fixture {
    base: ResolutionHarness,
    publisher: Publisher,
    manager: Manager,
    recorder: Recorder,
}

/// The gear's service principal, calling from `tenant`.
fn gear(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(GEAR)
        .subject_tenant_id(tenant)
        .subject_type("gts.cf.core.security.subject_service.v1~")
        .build()
        .expect("context")
}

fn instance_id(n: u128) -> Uuid {
    Uuid::from_u128(0x1000 + n)
}

impl Fixture {
    async fn new() -> Self {
        let base = ResolutionHarness::new().await;
        let publisher = ActivationPublisher::new(Arc::clone(&base.resolver), ActivationRepo);
        let manager = SubscriptionManager::new(
            Arc::clone(&base.resolver),
            ActivationRepo,
            FakeReadGate::allowing() as Arc<dyn ReadGate>,
            Arc::new(NoNotifyMetrics),
        );
        let recorder = ActivationRecorder::new(
            Arc::clone(&base.db),
            ActivationRepo,
            AuditStore::default(),
            Arc::new(NoNotifyMetrics),
        )
        .with_hierarchy(
            Arc::clone(&base.hierarchy) as Arc<dyn crate::domain::resolution::TenantHierarchy>
        );
        Self {
            base,
            publisher,
            manager,
            recorder,
        }
    }

    async fn declaration(&self, name: &str) -> Declaration {
        let conn = self.base.db.conn().expect("connection");
        DeclarationRepo
            .find_by_key(
                &conn,
                &AccessScope::allow_all(),
                self.base.key(name).as_str(),
            )
            .await
            .expect("lookup")
            .expect("declared")
    }

    /// The identity of instance `n` of the gear for `name` at `tenant`: of its
    /// subscription there, or of its state answered for that tenant.
    fn at(&self, n: u128, name: &str, tenant: Uuid) -> InstanceKey {
        InstanceKey {
            subscriber: GEAR.to_string(),
            instance_id: instance_id(n),
            key: self.base.key(name).as_str().to_owned(),
            tenant: tenant_text(tenant),
        }
    }

    /// Register instance `n` of the gear for `name` at `tenant` in `mode`, as
    /// the service does: admitted, checked for overlap, inserted.
    async fn subscribe(
        &self,
        n: u128,
        name: &str,
        tenant: Uuid,
        mode: SubscriptionMode,
    ) -> Result<Subscription, DomainError> {
        let conn = self.base.db.conn().expect("connection");
        let admission = self
            .manager
            .admit(
                &conn,
                &gear(tenant),
                &self.base.key(name),
                tenant,
                mode,
                Some(instance_id(n)),
                None,
            )
            .await?;
        self.manager.refuse_overlap(&conn, &admission).await?;
        let registration = self.manager.register_in(&conn, &admission).await?;
        self.manager.conclude(registration)
    }

    async fn subtree(&self, n: u128, name: &str, tenant: Uuid) -> Subscription {
        self.subscribe(n, name, tenant, SubscriptionMode::Subtree)
            .await
            .expect("a subtree subscription")
    }

    async fn single(&self, n: u128, name: &str, tenant: Uuid) -> Subscription {
        self.subscribe(n, name, tenant, SubscriptionMode::Tenant)
            .await
            .expect("a subscription to one tenant")
    }

    /// A change of `name` at `written` — to `value`, or the removal of its row
    /// there — recorded as the commit records it: qualified and looked for
    /// outstanding states under the lock, stored, then `record_change`.
    /// Returns the change's `change_ref` and the pairs it wrote states for.
    async fn change(
        &self,
        name: &str,
        id: Uuid,
        written: Uuid,
        value: Option<Value>,
    ) -> (Uuid, Vec<SubscriberTenant>) {
        let declaration = self.declaration(name).await;
        let conn = self.base.db.conn().expect("connection");
        let scope = AccessScope::allow_all();
        let pre_image = ValueRepo
            .find_one(&conn, &scope, id, written)
            .await
            .expect("row");
        let qualified = self
            .manager
            .resolve_subscribers(&conn, &declaration, written)
            .await
            .expect("qualified");
        let outstanding = self
            .manager
            .outstanding_below(&conn, &declaration, written)
            .await
            .expect("outstanding");
        if let Some(row) = &pre_image {
            ValueRepo
                .delete(&conn, &scope, id, written, row.last_change_at)
                .await
                .expect("cleared");
        }
        if let Some(value) = value {
            self.base.set(id, written, value).await;
        }
        let change_ref = Uuid::now_v7();
        let pairs = self
            .publisher
            .record_change(
                &conn,
                &RecordedChange {
                    declaration: &declaration,
                    written,
                    root: self.base.tree.root,
                    pre_image: pre_image.as_ref(),
                    change_ref,
                    qualified: &qualified,
                    outstanding: &outstanding,
                    plaintext: None,
                },
            )
            .await
            .expect("recorded");
        (change_ref, pairs)
    }

    async fn state(&self, at: &InstanceKey) -> Option<ActivationState> {
        let conn = self.base.db.conn().expect("connection");
        ActivationRepo.state(&conn, at).await.expect("state")
    }

    /// The tenants one subscription holds a state for, in order.
    async fn held_at(&self, subscription: &InstanceKey) -> Vec<String> {
        let conn = self.base.db.conn().expect("connection");
        ActivationRepo
            .states_of_subscription(&conn, subscription)
            .await
            .expect("states")
            .into_iter()
            .map(|state| state.tenant)
            .collect()
    }

    /// Settle the state at `at` as a faithful report would.
    async fn settle(&self, at: &InstanceKey, change_ref: Uuid) {
        let conn = self.base.db.conn().expect("connection");
        ActivationRepo
            .report(
                &conn,
                &Transition {
                    subscriber: at.subscriber.clone(),
                    instance_id: at.instance_id,
                    key: at.key.clone(),
                    tenant: at.tenant.clone(),
                    change_ref,
                    status: ActivationStatus::Succeeded,
                    applied_value: None,
                    detail: None,
                },
            )
            .await
            .expect("settled")
            .expect("the state was awaiting the change");
    }

    /// Call the state at `at` silent for `change_ref` and mark the
    /// subscription at `subscription`, as the delivery loop does.
    async fn silence(&self, at: &InstanceKey, subscription: &InstanceKey, change_ref: Uuid) {
        let conn = self.base.db.conn().expect("connection");
        let now = time::OffsetDateTime::now_utc();
        assert!(
            ActivationRepo
                .call_silent(&conn, at, change_ref, now)
                .await
                .expect("called silent"),
            "the state was awaiting the change"
        );
        ActivationRepo
            .mark_silent(&conn, subscription, now)
            .await
            .expect("marked");
    }

    async fn report(
        &self,
        n: u128,
        name: &str,
        tenant: Uuid,
        subscription_tenant: Option<Uuid>,
        change_ref: Uuid,
        applied: &str,
    ) -> ReportResult {
        self.recorder
            .receive_response(
                &gear(self.base.tree.root),
                BackResponse {
                    instance_id: Some(instance_id(n)),
                    change_ref: change_ref.to_string(),
                    tenant: tenant_text(tenant),
                    subscription_tenant: subscription_tenant.map(tenant_text),
                    key: self.base.key(name).as_str().to_owned(),
                    status: "success".to_owned(),
                    applied_value: Some(applied.to_owned()),
                    detail: None,
                },
            )
            .await
            .expect("the report is answered")
    }
    /// The activation read of `flag` at `tenant`, as the platform reads it.
    async fn read(&self, tenant: Uuid) -> crate::domain::activation::ActivationRead {
        self.recorder
            .activation_status(
                &self.base.resolver,
                &gear(self.base.tree.root),
                &AccessScope::allow_all(),
                &self.base.key("flag"),
                Some(tenant),
            )
            .await
            .expect("read")
    }
}

fn pair(tenant: Uuid) -> SubscriberTenant {
    SubscriberTenant {
        subscriber: GEAR.to_string(),
        tenant: tenant_text(tenant),
    }
}

// ---------------------------------------------------------------------------
// Which tenant a state is answered for
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_change_written_below_a_subtree_subscription_is_answered_for_the_written_tenant() {
    let f = Fixture::new().await;
    let (root, a, b) = (f.base.tree.root, f.base.tree.a, f.base.tree.b);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;

    let (at_a, pairs) = f.change("flag", id, a, Some(json!(true))).await;

    // One state, at the written tenant, owned by the subscription at the
    // root; the notification is the root pair's, where the gear holds its
    // interest.
    assert_eq!(pairs, vec![pair(root)]);
    let state = f.state(&f.at(1, "flag", a)).await.expect("a state at `a`");
    assert_eq!(state.subscription_tenant, tenant_text(root));
    assert_eq!(state.change_ref, at_a);
    assert_eq!(state.expected_value, "true");
    // `b` inherits the change and gets no state of its own; the root's value
    // did not change.
    assert!(f.state(&f.at(1, "flag", b)).await.is_none());
    assert!(f.state(&f.at(1, "flag", root)).await.is_none());

    // A change at another tenant below leaves the first state as it is: the
    // subscription holds one per written tenant.
    let (at_b, _) = f.change("flag", id, b, Some(json!(false))).await;
    assert_eq!(f.held_at(&f.at(1, "flag", root)).await, {
        let mut tenants = vec![tenant_text(a), tenant_text(b)];
        tenants.sort();
        tenants
    });
    assert_eq!(
        f.state(&f.at(1, "flag", a)).await.map(|s| s.change_ref),
        Some(at_a)
    );
    assert_eq!(
        f.state(&f.at(1, "flag", b)).await.map(|s| s.change_ref),
        Some(at_b)
    );
}

#[tokio::test]
async fn a_change_at_or_above_a_subtree_subscriptions_tenant_is_answered_for_that_tenant() {
    let f = Fixture::new().await;
    let (root, a, b) = (f.base.tree.root, f.base.tree.a, f.base.tree.b);
    let cascading = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    let global = f.base.declare("limit", scope_class::GLOBAL, json!(1)).await;
    for name in ["flag", "limit"] {
        f.subtree(1, name, a).await;
    }

    // Written above: the value `a` inherits changed, and the state is `a`'s
    // own — the subscription's tenant, as for a subscription to one tenant.
    let (from_root, pairs) = f.change("flag", cascading, root, Some(json!(true))).await;
    assert_eq!(pairs, vec![pair(a)]);
    let state = f.state(&f.at(1, "flag", a)).await.expect("a state at `a`");
    assert_eq!(
        (state.subscription_tenant.as_str(), state.change_ref),
        (tenant_text(a).as_str(), from_root)
    );
    assert!(f.state(&f.at(1, "flag", root)).await.is_none());
    assert!(f.state(&f.at(1, "flag", b)).await.is_none());

    // Written at its own tenant: the same state, replaced.
    let (at_own, _) = f.change("flag", cascading, a, Some(json!(false))).await;
    assert_eq!(f.held_at(&f.at(1, "flag", a)).await, vec![tenant_text(a)]);
    assert_eq!(
        f.state(&f.at(1, "flag", a)).await.map(|s| s.change_ref),
        Some(at_own)
    );

    // A `global` value lives at the root alone: answered for the
    // subscription's tenant, never for the root it does not cover.
    let (_, pairs) = f.change("limit", global, root, Some(json!(2))).await;
    assert_eq!(pairs, vec![pair(a)]);
    assert_eq!(f.held_at(&f.at(1, "limit", a)).await, vec![tenant_text(a)]);
}

#[tokio::test]
async fn a_local_change_below_reaches_a_subtree_subscription_and_no_subscription_to_one_tenant() {
    let f = Fixture::new().await;
    let (root, a) = (f.base.tree.root, f.base.tree.a);
    let id = f
        .base
        .declare("zone", scope_class::LOCAL, json!("none"))
        .await;
    f.subtree(1, "zone", root).await;
    // Another process of the gear, subscribed to the root alone.
    f.single(2, "zone", root).await;

    let (change_ref, pairs) = f.change("zone", id, a, Some(json!("eu"))).await;

    assert_eq!(pairs, vec![pair(root)]);
    assert_eq!(
        f.state(&f.at(1, "zone", a)).await.map(|s| s.change_ref),
        Some(change_ref)
    );
    assert!(
        f.held_at(&f.at(2, "zone", root)).await.is_empty(),
        "a `local` value at `a` is not the root's"
    );
}

#[tokio::test]
async fn one_change_is_answered_for_its_own_tenant_by_each_mode() {
    // Two processes of the gear: one subscribed to `b` alone, one to the
    // root's subtree. A change at `a`, which `b` inherits.
    let f = Fixture::new().await;
    let (root, a, b) = (f.base.tree.root, f.base.tree.a, f.base.tree.b);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.single(1, "flag", b).await;
    f.subtree(2, "flag", root).await;

    let (change_ref, mut pairs) = f.change("flag", id, a, Some(json!(true))).await;

    pairs.sort_by(|x, y| x.tenant.cmp(&y.tenant));
    let mut expected = vec![pair(b), pair(root)];
    expected.sort_by(|x, y| x.tenant.cmp(&y.tenant));
    assert_eq!(pairs, expected);
    // The one tenant answers for itself, where the value it reads changed...
    let single = f.state(&f.at(1, "flag", b)).await.expect("a state at `b`");
    assert_eq!(single.subscription_tenant, tenant_text(b));
    // ...the subtree for the tenant the change was written at.
    let wide = f.state(&f.at(2, "flag", a)).await.expect("a state at `a`");
    assert_eq!(wide.subscription_tenant, tenant_text(root));
    assert_eq!(
        (single.change_ref, wide.change_ref),
        (change_ref, change_ref)
    );
    assert!(f.state(&f.at(2, "flag", b)).await.is_none());
}

#[tokio::test]
async fn nothing_written_in_a_standalone_tenant_reaches_a_subscription_above_it() {
    let f = Fixture::new().await;
    let (root, a, s) = (f.base.tree.root, f.base.tree.a, f.base.tree.s);
    // A tenant under the standalone one, administered from within it.
    let under = Uuid::new_v4();
    f.base.hierarchy.add_tenant(under, s);
    let cascading = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    let local = f
        .base
        .declare("zone", scope_class::LOCAL, json!("none"))
        .await;
    for name in ["flag", "zone"] {
        f.subtree(1, name, root).await;
        f.subtree(2, name, a).await;
        // Subscribed from within: the standalone tenant's own subtree.
        f.subtree(3, name, s).await;
    }

    // Each write changes the value in force where it is written: the one at
    // `under` differs from what it inherited from `s`.
    for (name, id, values) in [
        ("flag", cascading, [json!(true), json!(false)]),
        ("zone", local, [json!("eu"), json!("us")]),
    ] {
        for (written, value) in [s, under].into_iter().zip(values) {
            let (change_ref, pairs) = f.change(name, id, written, Some(value)).await;
            assert_eq!(pairs, vec![pair(s)], "{name} at {written}");
            assert_eq!(
                f.state(&f.at(3, name, written)).await.map(|x| x.change_ref),
                Some(change_ref)
            );
        }
        for above in [(1, root), (2, a)] {
            assert!(
                f.held_at(&f.at(above.0, name, above.1)).await.is_empty(),
                "{name}: the barrier seals the subtree below it"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// A later change from above
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_change_from_above_that_alters_the_value_below_replaces_what_was_left_there() {
    let f = Fixture::new().await;
    let (root, a) = (f.base.tree.root, f.base.tree.a);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    f.subtree(2, "flag", root).await;

    // `a` gets a value of its own, and one instance confirms it...
    let (set_at_a, _) = f.change("flag", id, a, Some(json!(true))).await;
    f.settle(&f.at(1, "flag", a), set_at_a).await;
    // ...then loses it again: the removal is unanswered by both.
    let (removed_at_a, _) = f.change("flag", id, a, None).await;
    assert_eq!(
        f.state(&f.at(1, "flag", a))
            .await
            .map(|s| (s.change_ref, s.status)),
        Some((removed_at_a, ActivationStatus::Awaiting))
    );

    // The root's value changes before either answers: `a` inherits it, so the
    // value the removal's states expect at `a` is no longer in force.
    let (at_root, pairs) = f.change("flag", id, root, Some(json!(true))).await;

    assert_eq!(pairs, vec![pair(root)]);
    for n in [1, 2] {
        assert!(
            f.state(&f.at(n, "flag", a)).await.is_none(),
            "instance {n}: the state left at `a` is gone with the expectation it held"
        );
        assert_eq!(
            f.state(&f.at(n, "flag", root)).await.map(|s| s.change_ref),
            Some(at_root),
            "instance {n}: the change's own state stands for it"
        );
    }
}

#[tokio::test]
async fn a_change_from_above_leaves_a_state_below_it_does_not_alter() {
    let f = Fixture::new().await;
    let (root, a, c) = (f.base.tree.root, f.base.tree.a, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;

    // `a` holds a value of its own, unanswered: it shadows the root's.
    let (at_a, _) = f.change("flag", id, a, Some(json!(true))).await;
    // `c` was set and removed, and the removal confirmed: nothing unsettled.
    f.change("flag", id, c, Some(json!(true))).await;
    let (removed_at_c, _) = f.change("flag", id, c, None).await;
    f.settle(&f.at(1, "flag", c), removed_at_c).await;

    let (at_root, _) = f.change("flag", id, root, Some(json!(true))).await;

    assert_eq!(
        f.state(&f.at(1, "flag", a))
            .await
            .map(|s| (s.change_ref, s.status)),
        Some((at_a, ActivationStatus::Awaiting)),
        "shadowed by its own value: still owed"
    );
    assert_eq!(
        f.state(&f.at(1, "flag", c))
            .await
            .map(|s| (s.change_ref, s.status)),
        Some((removed_at_c, ActivationStatus::Succeeded)),
        "a settled account of the last change written there stays"
    );
    assert_eq!(
        f.state(&f.at(1, "flag", root)).await.map(|s| s.change_ref),
        Some(at_root)
    );
}

#[tokio::test]
async fn a_state_of_a_subscription_to_the_tenant_itself_is_never_taken_as_one_left_below() {
    // A process subscribed to `a` alone and one to the root's subtree, both
    // owing an answer at `a`; then a change from the root reaches `a`.
    let f = Fixture::new().await;
    let (root, a) = (f.base.tree.root, f.base.tree.a);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.single(1, "flag", a).await;
    f.subtree(2, "flag", root).await;
    f.change("flag", id, a, Some(json!(true))).await;
    f.change("flag", id, a, None).await;

    let (at_root, _) = f.change("flag", id, root, Some(json!(true))).await;

    // The one tenant's state is overwritten in place, as ever; the subtree's
    // state at `a` goes and its state at the root stands for the change.
    assert_eq!(
        f.state(&f.at(1, "flag", a)).await.map(|s| s.change_ref),
        Some(at_root)
    );
    assert_eq!(
        f.held_at(&f.at(2, "flag", root)).await,
        vec![tenant_text(root)]
    );
}

// ---------------------------------------------------------------------------
// Overlap
// ---------------------------------------------------------------------------

fn refused(outcome: &Result<Subscription, DomainError>) -> bool {
    matches!(outcome, Err(DomainError::Conflict { .. }))
}

#[tokio::test]
async fn one_instance_holds_no_two_subscriptions_of_which_one_covers_the_other() {
    use SubscriptionMode::{Subtree, Tenant};
    let f = Fixture::new().await;
    let (root, a, b, c, sealed) = (
        f.base.tree.root,
        f.base.tree.a,
        f.base.tree.b,
        f.base.tree.c,
        f.base.tree.s,
    );
    f.base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.base
        .declare("other", scope_class::CASCADING, json!(false))
        .await;

    f.subtree(1, "flag", a).await;
    // The same tenant the other way, a tenant inside the subtree, and a
    // subtree that would hold the one it has.
    assert!(refused(&f.subscribe(1, "flag", a, Tenant).await));
    assert!(refused(&f.subscribe(1, "flag", b, Tenant).await));
    assert!(refused(&f.subscribe(1, "flag", b, Subtree).await));
    assert!(refused(&f.subscribe(1, "flag", root, Subtree).await));
    // Nothing was registered by a refused call.
    let conn = f.base.db.conn().expect("connection");
    let held = ActivationRepo
        .of_instance(
            &conn,
            &GEAR.to_string(),
            instance_id(1),
            f.base.key("flag").as_str(),
        )
        .await
        .expect("held");
    assert_eq!(
        held.iter()
            .map(|s| (s.tenant.clone(), s.mode))
            .collect::<Vec<_>>(),
        vec![(tenant_text(a), Subtree)]
    );

    // What does not overlap: a repeat in the mode it holds, a sibling branch,
    // a tenant above it subscribed to alone, the standalone tenant below it —
    // sealed from the subtree — another key, and another instance.
    f.subtree(1, "flag", a).await;
    f.subtree(1, "flag", c).await;
    f.single(1, "flag", root).await;
    f.single(1, "flag", sealed).await;
    f.single(1, "other", b).await;
    f.single(2, "flag", b).await;

    // The other order: a tenant held alone refuses the subtree over it.
    assert!(refused(&f.subscribe(2, "flag", a, Subtree).await));
    assert!(refused(&f.subscribe(2, "flag", b, Subtree).await));
    f.subtree(2, "flag", c).await;
}

#[tokio::test]
async fn a_registration_for_one_tenant_asks_the_resolver_nothing_about_overlap() {
    let f = Fixture::new().await;
    let (root, a, b) = (f.base.tree.root, f.base.tree.a, f.base.tree.b);
    f.base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.single(1, "flag", root).await;
    f.single(1, "flag", a).await;
    let conn = f.base.db.conn().expect("connection");
    let admission = f
        .manager
        .admit(
            &conn,
            &gear(b),
            &f.base.key("flag"),
            b,
            SubscriptionMode::Tenant,
            Some(instance_id(1)),
            None,
        )
        .await
        .expect("admitted");

    // With the resolver down, the check still answers: it has nothing to ask.
    f.base.hierarchy.set_membership_unavailable(true);
    f.manager
        .refuse_overlap(&conn, &admission)
        .await
        .expect("no subtree subscription, no question");
}

// ---------------------------------------------------------------------------
// The subscription's states together
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unsubscribe_takes_every_state_of_a_subtree_subscription_and_no_siblings() {
    let f = Fixture::new().await;
    let (root, a, c) = (f.base.tree.root, f.base.tree.a, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    f.subtree(2, "flag", root).await;
    f.change("flag", id, a, Some(json!(true))).await;
    f.change("flag", id, c, Some(json!(true))).await;
    assert_eq!(f.held_at(&f.at(1, "flag", root)).await.len(), 2);

    let conn = f.base.db.conn().expect("connection");
    f.manager
        .unsubscribe_in(&conn, &f.at(1, "flag", root))
        .await
        .expect("unsubscribed");

    assert!(f.held_at(&f.at(1, "flag", root)).await.is_empty());
    assert!(f.state(&f.at(1, "flag", a)).await.is_none());
    assert_eq!(
        f.held_at(&f.at(2, "flag", root)).await.len(),
        2,
        "the sibling instance keeps its own"
    );
    // Nothing is left for the orphan sweep.
    assert_eq!(ActivationRepo.sweep_orphans(&conn).await.expect("swept"), 0);
}

#[tokio::test]
async fn a_repeat_registration_re_arms_every_silent_state_of_a_subtree_subscription() {
    let f = Fixture::new().await;
    let (root, a, c) = (f.base.tree.root, f.base.tree.a, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    let (at_a, _) = f.change("flag", id, a, Some(json!(true))).await;
    let (at_c, _) = f.change("flag", id, c, Some(json!(true))).await;
    let subscription = f.at(1, "flag", root);
    f.silence(&f.at(1, "flag", a), &subscription, at_a).await;
    f.silence(&f.at(1, "flag", c), &subscription, at_c).await;

    let again = f.subtree(1, "flag", root).await;

    assert!(again.silent_since.is_none(), "the silence ended");
    for tenant in [a, c] {
        let state = f.state(&f.at(1, "flag", tenant)).await.expect("kept");
        assert_eq!(
            (state.status, state.deliveries, state.silent_since),
            (ActivationStatus::Awaiting, 0, None)
        );
    }
}

#[tokio::test]
async fn a_silent_instance_is_left_out_while_a_sibling_answers_for_the_same_tenant() {
    let f = Fixture::new().await;
    let (root, a, c) = (f.base.tree.root, f.base.tree.a, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    f.subtree(2, "flag", root).await;
    let (first, _) = f.change("flag", id, a, Some(json!(true))).await;
    f.silence(&f.at(2, "flag", a), &f.at(2, "flag", root), first)
        .await;

    // The next change, at another tenant: the live sibling alone is expected.
    f.change("flag", id, c, Some(json!(true))).await;
    assert!(f.state(&f.at(1, "flag", c)).await.is_some());
    assert!(f.state(&f.at(2, "flag", c)).await.is_none());
    // Its state of the earlier change, at the other tenant, is not this
    // change's to clear.
    assert_eq!(
        f.state(&f.at(2, "flag", a)).await.map(|s| s.status),
        Some(ActivationStatus::Silent)
    );

    // A change at the tenant it is silent for clears that state with the
    // sibling's, and writes the sibling's alone.
    let (second, _) = f.change("flag", id, a, Some(json!(false))).await;
    assert_eq!(
        f.state(&f.at(1, "flag", a)).await.map(|s| s.change_ref),
        Some(second)
    );
    assert!(f.state(&f.at(2, "flag", a)).await.is_none());
}

#[tokio::test]
async fn a_report_for_another_tenant_brings_a_silent_subtree_instance_back() {
    let f = Fixture::new().await;
    let (root, a, c) = (f.base.tree.root, f.base.tree.a, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    f.subtree(2, "flag", root).await;
    let (first, _) = f.change("flag", id, a, Some(json!(true))).await;
    f.silence(&f.at(2, "flag", a), &f.at(2, "flag", root), first)
        .await;

    // A change at another tenant leaves it out; it hears the notification its
    // sibling is sent all the same, and reports.
    let (second, _) = f.change("flag", id, c, Some(json!(true))).await;
    assert!(f.state(&f.at(2, "flag", c)).await.is_none());
    let answered = f.report(2, "flag", c, Some(root), second, "true").await;
    assert_eq!(answered, ReportResult::Ignored, "it has no state there");

    // It is alive: the state it went silent on is due again, and its silence
    // ended although that state was at another tenant than the reported one.
    let state = f.state(&f.at(2, "flag", a)).await.expect("kept");
    assert_eq!(
        (state.status, state.deliveries, state.silent_since),
        (ActivationStatus::Awaiting, 0, None)
    );
    f.change("flag", id, c, Some(json!(false))).await;
    assert!(
        f.state(&f.at(2, "flag", c)).await.is_some(),
        "the next change expects it again"
    );
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_state_below_is_delivered_in_its_subscriptions_pair_and_called_silent_at_its_tenant() {
    use crate::audit::AuditOutcome;
    use crate::domain::activation::NotificationStore as _;
    use crate::infra::storage::notification_store::DbNotificationStore;

    let f = Fixture::new().await;
    let (root, a) = (f.base.tree.root, f.base.tree.a);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    f.subtree(2, "flag", root).await;
    let (change_ref, _) = f.change("flag", id, a, Some(json!(true))).await;
    let conn = f.base.db.conn().expect("connection");
    let now = time::OffsetDateTime::now_utc();
    let later = now + time::Duration::days(1);

    // Due in the pair of the subscription's tenant — where the gear holds its
    // interest — each entry naming the tenant it is answered for.
    let due = ActivationRepo.due(&conn, later).await.expect("due");
    assert_eq!(due.len(), 2, "one row per instance");
    assert!(due.iter().all(|row| row.pair == pair(root)
        && row.change.tenant == tenant_text(a)
        && row.change.change_ref == change_ref));
    assert_eq!(
        ActivationRepo
            .due_of(&conn, &pair(root), later)
            .await
            .expect("due")
            .len(),
        2
    );
    assert!(
        ActivationRepo
            .due_of(&conn, &pair(a), later)
            .await
            .expect("due")
            .is_empty(),
        "no pair at the written tenant: nobody is subscribed there"
    );

    // An accepted publication counts on the states at the written tenant.
    assert_eq!(
        ActivationRepo
            .stamp_due(&conn, &due, now)
            .await
            .expect("stamped"),
        2
    );
    assert_eq!(
        f.state(&f.at(1, "flag", a)).await.map(|s| s.deliveries),
        Some(1)
    );

    // The call of silence: the state at the written tenant, the subscription
    // at its own, and the record under the change at the written tenant.
    let store = DbNotificationStore::new(Arc::clone(&f.base.db), AuditStore::default());
    let row = ActivationRepo
        .due(&conn, later)
        .await
        .expect("due")
        .into_iter()
        .find(|row| row.instance_id == instance_id(2))
        .expect("instance 2 is due");
    let silenced = store
        .silence(&row)
        .await
        .expect("the call")
        .expect("matched its state");
    assert!(silenced.incomplete, "the sibling at `a` is still awaiting");
    assert_eq!(
        f.state(&f.at(2, "flag", a)).await.map(|s| s.status),
        Some(ActivationStatus::Silent)
    );
    let subscription = ActivationRepo
        .find(&conn, &f.at(2, "flag", root))
        .await
        .expect("lookup")
        .expect("subscribed");
    assert!(subscription.silent_since.is_some());
    let records = AuditStore::reports_for(
        &conn,
        &AccessScope::allow_all(),
        f.base.key("flag").as_str(),
        &[change_ref],
    )
    .await
    .expect("records");
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].tenant_id, records[0].outcome),
        (Some(a), AuditOutcome::Silent)
    );

    // Forgetting the silent subscription takes its states with it.
    assert!(
        ActivationRepo
            .forget(&conn, &f.at(2, "flag", root), later)
            .await
            .expect("forgotten")
    );
    assert!(f.state(&f.at(2, "flag", a)).await.is_none());
    assert!(f.state(&f.at(1, "flag", a)).await.is_some());
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_report_for_the_written_tenant_settles_the_subtree_subscriptions_state() {
    let f = Fixture::new().await;
    let (root, a, b, c) = (
        f.base.tree.root,
        f.base.tree.a,
        f.base.tree.b,
        f.base.tree.c,
    );
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", root).await;
    let (change_ref, _) = f.change("flag", id, a, Some(json!(true))).await;
    // The delivery loop called it silent meanwhile.
    f.silence(&f.at(1, "flag", a), &f.at(1, "flag", root), change_ref)
        .await;

    // The SDK names the handle's tenant; the report is for the bundle's.
    let answer = f.report(1, "flag", a, Some(root), change_ref, "true").await;

    assert_eq!(answer, ReportResult::Applied);
    let state = f.state(&f.at(1, "flag", a)).await.expect("kept");
    assert_eq!(state.status, ActivationStatus::Succeeded);
    // The report ended the silence of the subscription the state belongs to,
    // which is not at the reported tenant.
    let conn = f.base.db.conn().expect("connection");
    let subscription = ActivationRepo
        .find(&conn, &f.at(1, "flag", root))
        .await
        .expect("lookup")
        .expect("subscribed");
    assert!(subscription.silent_since.is_none());
    // The record is the written tenant's, under the change it answers.
    let records = AuditStore::reports_for(
        &conn,
        &AccessScope::allow_all(),
        f.base.key("flag").as_str(),
        &[change_ref],
    )
    .await
    .expect("records");
    assert_eq!(records.len(), 1, "the report's record");
    assert_eq!(records[0].tenant_id, Some(a));

    // A tenant that inherits the change holds no state: nothing is settled,
    // and the instance is still subscribed.
    assert_eq!(
        f.report(1, "flag", b, Some(root), change_ref, "true").await,
        ReportResult::Ignored
    );
    // The same when the caller could not name the subscription.
    assert_eq!(
        f.report(1, "flag", b, None, change_ref, "true").await,
        ReportResult::Ignored
    );
    // A subscription the instance does not hold.
    assert_eq!(
        f.report(1, "flag", c, Some(c), change_ref, "true").await,
        ReportResult::NotSubscribed
    );
    assert_eq!(
        f.report(2, "flag", a, None, change_ref, "true").await,
        ReportResult::NotSubscribed,
        "another instance, with no subscription at all"
    );
}

#[tokio::test]
async fn a_report_without_a_named_subscription_is_not_subscribed_once_the_covering_one_is_gone() {
    // Subtree subscriptions at `a` and at `c`, which do not overlap: a report
    // for `b`, below `a`, answers for the one at `a`. Once that one is gone the
    // instance holds nothing that covers `b`, the one at `c` notwithstanding,
    // and the answer says so, for the SDK to register the key again.
    let f = Fixture::new().await;
    let (a, b, c) = (f.base.tree.a, f.base.tree.b, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.subtree(1, "flag", a).await;
    f.subtree(1, "flag", c).await;
    let (change_ref, _) = f.change("flag", id, b, Some(json!(true))).await;
    assert_eq!(
        f.report(1, "flag", b, None, change_ref, "true").await,
        ReportResult::Applied
    );

    let conn = f.base.db.conn().expect("connection");
    f.manager
        .unsubscribe_in(&conn, &f.at(1, "flag", a))
        .await
        .expect("unsubscribed");
    assert_eq!(
        f.report(1, "flag", b, None, change_ref, "true").await,
        ReportResult::NotSubscribed
    );
}

#[tokio::test]
async fn a_report_without_a_named_subscription_finds_the_one_at_the_tenant_first() {
    // An instance subscribed to `c` alone and to the subtree of `a`: a report
    // for `c` answers for the subscription there, not for the subtree one.
    let f = Fixture::new().await;
    let (a, c) = (f.base.tree.a, f.base.tree.c);
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    f.single(1, "flag", c).await;
    f.subtree(1, "flag", a).await;
    let (change_ref, _) = f.change("flag", id, c, Some(json!(true))).await;

    assert_eq!(
        f.report(1, "flag", c, None, change_ref, "true").await,
        ReportResult::Applied
    );

    // Once the subscription at `c` is gone, naming it answers that it is
    // gone, whatever else the instance holds.
    let conn = f.base.db.conn().expect("connection");
    f.manager
        .unsubscribe_in(&conn, &f.at(1, "flag", c))
        .await
        .expect("unsubscribed");
    assert_eq!(
        f.report(1, "flag", c, Some(c), change_ref, "true").await,
        ReportResult::NotSubscribed
    );
}

// ---------------------------------------------------------------------------
// The activation read
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_read_at_the_written_tenant_shows_the_subtree_subscribers_account() {
    let f = Fixture::new().await;
    let (root, a, b, c) = (
        f.base.tree.root,
        f.base.tree.a,
        f.base.tree.b,
        f.base.tree.c,
    );
    let id = f
        .base
        .declare("flag", scope_class::CASCADING, json!(false))
        .await;
    for n in [1, 2] {
        f.subtree(n, "flag", root).await;
    }
    // A third process of the gear, on another branch, silent there.
    f.subtree(3, "flag", c).await;
    let (at_c, _) = f.change("flag", id, c, Some(json!(true))).await;
    f.silence(&f.at(3, "flag", c), &f.at(3, "flag", c), at_c)
        .await;
    // Instance 2 falls silent on a first change at `a`, and the next one
    // leaves it out.
    let (first, _) = f.change("flag", id, a, Some(json!(true))).await;
    f.silence(&f.at(2, "flag", a), &f.at(2, "flag", root), first)
        .await;
    let (second, _) = f.change("flag", id, a, Some(json!(false))).await;

    // At the written tenant: the one expected instance, and the silent one
    // the change left out — a subtree subscription of the root, which covers
    // `a`. The silent subscription on the other branch does not.
    let at_a = f.read(a).await;
    assert_eq!(at_a.items.len(), 1);
    let item = &at_a.items[0];
    assert_eq!(item.change_ref, second);
    assert_eq!(
        (item.expected, item.silent_excluded, item.outcome),
        (1, 1, ChangeOutcome::Awaiting)
    );
    assert_eq!(
        item.instances
            .iter()
            .map(|e| (e.instance_id, e.excluded))
            .collect::<Vec<_>>(),
        vec![(Some(instance_id(1)), false), (Some(instance_id(2)), true)]
    );

    // A tenant that inherits the change shows nothing of it, and neither does
    // the subscription's own tenant: no change was written at either.
    assert!(f.read(b).await.items.is_empty());
    assert!(f.read(root).await.items.is_empty());
}

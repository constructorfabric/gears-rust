//! A subtree handle in the in-process client: the mode its keys register in,
//! the one tenant interest it holds, the entries of a notification it hears
//! and a handle for the one tenant passes over, where it re-reads and what it
//! reports for, and the terminal refusal of an overlapping key.

use super::*;

impl Fixture {
    async fn subscribe_subtree(
        &self,
        keys: &[&str],
        at: Uuid,
        handler: &Arc<Recorder>,
    ) -> SubscriptionHandle {
        self.client
            .subscribe_subtree(
                &ctx_of(GEAR),
                keys.iter().map(|k| key(k)).collect(),
                at.to_string(),
                Arc::clone(handler) as Arc<dyn SettingChangeHandler>,
            )
            .await
            .expect("subscribe_subtree answers a handle")
    }
}

/// A notification of `at` whose entries each name the tenant they are answered
/// for when that is not `at`.
fn notification_below(at: Uuid, changes: &[(&str, Uuid, Option<Uuid>)]) -> Value {
    json!({
        "tenant": at.to_string(),
        "subscriber": Uuid::from_u128(GEAR).to_string(),
        "changes": changes
            .iter()
            .map(|(k, r, below)| match below {
                Some(below) => json!({
                    "key": key(k).as_str(),
                    "change_ref": r,
                    "changed_tenant": below.to_string(),
                }),
                None => json!({ "key": key(k).as_str(), "change_ref": r }),
            })
            .collect::<Vec<_>>(),
    })
}

/// `(key, change_ref, tenant, subscription_tenant)` of every report, sorted.
fn reported(f: &Fixture) -> Vec<(String, String, String, Option<String>)> {
    let mut seen: Vec<_> = f
        .backend
        .reports()
        .into_iter()
        .map(|(_, r)| (r.key, r.change_ref, r.tenant, r.subscription_tenant))
        .collect();
    seen.sort();
    seen
}

#[tokio::test]
async fn a_subtree_handle_registers_each_key_in_subtree_mode_and_holds_one_interest() {
    let f = fixture(true, timing());
    let handler = Recorder::applying();

    let handle = f.subscribe_subtree(&["a", "b"], tenant(1), &handler).await;
    until("the keys to register", || {
        ["a", "b"].iter().all(|k| is_registered(&handle, k))
    })
    .await;

    let mut modes = f.backend.modes.lock().unwrap().clone();
    modes.sort_by(|x, y| x.0.as_str().cmp(y.0.as_str()));
    assert_eq!(
        modes,
        vec![
            (key("a"), tenant(1), SubscriptionMode::Subtree),
            (key("b"), tenant(1), SubscriptionMode::Subtree),
        ]
    );
    // One interest, at the handle's tenant, whatever lies below it.
    assert_eq!(
        f.client
            .groups()
            .tenants_of(&Uuid::from_u128(GEAR).to_string()),
        Some([tenant(1)].into_iter().collect())
    );
    // And a subscription to the one tenant still registers as one.
    let single = f.subscribe(&["c"], tenant(2), &handler).await;
    until("the key to register", || is_registered(&single, "c")).await;
    assert_eq!(
        f.backend.modes.lock().unwrap().last(),
        Some(&(key("c"), tenant(2), SubscriptionMode::Tenant))
    );
}

#[tokio::test]
async fn an_entry_for_a_tenant_below_is_a_subtree_handles_alone_read_and_reported_there() {
    let f = fixture(true, timing());
    let (wide, single) = (Recorder::applying(), Recorder::applying());
    let wide_handle = f.subscribe_subtree(&["wide"], tenant(1), &wide).await;
    let single_handle = f.subscribe(&["single"], tenant(1), &single).await;
    until("the keys to register", || {
        is_registered(&wide_handle, "wide") && is_registered(&single_handle, "single")
    })
    .await;
    until("the stream to open", || f.broker.opened_streams() >= 1).await;
    f.reader.set("wide", json!("w"));
    f.reader.set("single", json!("s"));
    let before = f.reader.requests().len();
    let below = tenant(7);
    let (wide_below, single_below, wide_own, single_own) =
        (tenant(0xc1), tenant(0xc2), tenant(0xc3), tenant(0xc4));

    deliver(
        &f,
        tenant(1),
        notification_below(
            tenant(1),
            &[
                ("single", single_own, None),
                ("single", single_below, Some(below)),
                ("wide", wide_own, None),
                ("wide", wide_below, Some(below)),
            ],
        ),
    );
    until("the three reports", || f.backend.reports().len() == 3).await;

    // The subtree handle: its own tenant's bundle first, then the one for
    // the tenant below, each read where it is answered for.
    assert_eq!(
        wide.bundles()
            .iter()
            .map(|b| (b.tenant.clone(), b.changes[0].change_ref))
            .collect::<Vec<_>>(),
        vec![
            (tenant(1).to_string(), Some(wide_own)),
            (below.to_string(), Some(wide_below)),
        ]
    );
    // The handle for the one tenant passes over the entry below.
    assert_eq!(
        single
            .bundles()
            .iter()
            .map(|b| (b.tenant.clone(), b.changes[0].change_ref))
            .collect::<Vec<_>>(),
        vec![(tenant(1).to_string(), Some(single_own))]
    );
    let mut reads: Vec<(String, String)> = f.reader.requests()[before..]
        .iter()
        .map(|r| (r.key.as_str().to_owned(), r.scope.clone()))
        .collect();
    reads.sort();
    let mut expected_reads = vec![
        (
            key("single").as_str().to_owned(),
            format!("/tenants/{}", tenant(1)),
        ),
        (
            key("wide").as_str().to_owned(),
            format!("/tenants/{}", tenant(1)),
        ),
        (key("wide").as_str().to_owned(), format!("/tenants/{below}")),
    ];
    expected_reads.sort();
    assert_eq!(
        reads, expected_reads,
        "nothing is read for the entry passed over"
    );
    // Every report is for its bundle's tenant and names the handle's.
    let own = Some(tenant(1).to_string());
    let mut expected = vec![
        (
            key("single").as_str().to_owned(),
            single_own.to_string(),
            tenant(1).to_string(),
            own.clone(),
        ),
        (
            key("wide").as_str().to_owned(),
            wide_own.to_string(),
            tenant(1).to_string(),
            own.clone(),
        ),
        (
            key("wide").as_str().to_owned(),
            wide_below.to_string(),
            below.to_string(),
            own,
        ),
    ];
    expected.sort();
    assert_eq!(reported(&f), expected);
}

#[tokio::test]
async fn a_key_refused_for_overlap_is_refused_terminally_and_never_retried() {
    let f = fixture(true, timing());
    f.backend.register_always_fails("a", RegisterError::Overlap);
    let handler = Recorder::applying();

    let handle = f.subscribe_subtree(&["a", "b"], tenant(1), &handler).await;
    until("the keys to settle", || {
        is_registered(&handle, "b") && matches!(state_of(&handle, "a"), KeyState::Refused { .. })
    })
    .await;

    assert!(matches!(
        state_of(&handle, "a"),
        KeyState::Refused {
            reason: RefusedReason::Overlap
        }
    ));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(f.backend.register_calls("a"), 1, "terminal: never retried");
    assert!(
        f.logs
            .text()
            .contains("covers this one or is covered by it"),
        "the refusal is logged with its reason"
    );
}

#[tokio::test]
async fn a_direct_report_names_the_subscription_of_the_handle_that_holds_the_key() {
    let f = fixture(true, timing());
    let handler = Recorder::applying();
    let wide = f.subscribe_subtree(&["wide"], tenant(1), &handler).await;
    let single = f.subscribe(&["single"], tenant(2), &handler).await;
    until("the keys to register", || {
        is_registered(&wide, "wide") && is_registered(&single, "single")
    })
    .await;
    let ctx = ctx_of(GEAR);
    let report = |name: &'static str, at: Uuid| {
        let (f, ctx) = (&f, &ctx);
        async move {
            f.client
                .report_outcome(
                    ctx,
                    tenant(0xca),
                    at.to_string(),
                    key(name),
                    ActivationOutcome::Success {
                        applied_value: json!(1),
                    },
                )
                .await
                .expect("answers")
        }
    };

    // For a tenant below the subtree handle's: the handle's tenant is named.
    report("wide", tenant(7)).await;
    // For the tenant of a handle to that tenant: that tenant.
    report("single", tenant(2)).await;
    // For a key no live handle holds: none — the service finds it.
    report("stray", tenant(2)).await;

    let named: Vec<Option<String>> = f
        .backend
        .reports()
        .into_iter()
        .map(|(_, r)| r.subscription_tenant)
        .collect();
    assert_eq!(
        named,
        vec![
            Some(tenant(1).to_string()),
            Some(tenant(2).to_string()),
            None
        ]
    );
}

#[tokio::test]
async fn a_report_answered_not_subscribed_re_registers_the_subtree_handles_key() {
    let f = fixture(true, timing());
    let handler = Recorder::applying();
    let handle = f.subscribe_subtree(&["wide"], tenant(1), &handler).await;
    until("the key to register", || is_registered(&handle, "wide")).await;
    until("the stream to open", || f.broker.opened_streams() >= 1).await;
    f.reader.set("wide", json!("w"));
    f.backend
        .report_answers
        .lock()
        .unwrap()
        .push_back(Ok(crate::domain::activation::ReportResult::NotSubscribed));

    // A change written below, reported for that tenant: the service holds no
    // subscription of the process any more.
    deliver(
        &f,
        tenant(1),
        notification_below(tenant(1), &[("wide", tenant(0xc1), Some(tenant(7)))]),
    );

    until("the key to be registered again", || {
        f.backend.register_calls("wide") == 2
    })
    .await;
    until("the key to settle", || is_registered(&handle, "wide")).await;
    assert_eq!(
        f.backend.modes.lock().unwrap().last(),
        Some(&(key("wide"), tenant(1), SubscriptionMode::Subtree)),
        "registered again at the handle's tenant, in its mode"
    );
}

/// Two subtree handles of one key: a direct report for a tenant below cannot
/// name which subscription it answers for. Answered `not_subscribed`, the
/// subscription that covered the tenant is gone and which one is not said:
/// every subtree handle of the key registers it again.
#[tokio::test]
async fn an_unnamed_report_answered_not_subscribed_re_registers_every_subtree_handle_of_the_key() {
    let f = fixture(true, timing());
    let handler = Recorder::applying();
    let first = f.subscribe_subtree(&["wide"], tenant(1), &handler).await;
    let second = f.subscribe_subtree(&["wide"], tenant(2), &handler).await;
    until("the key to register", || {
        is_registered(&first, "wide") && is_registered(&second, "wide")
    })
    .await;
    assert_eq!(f.backend.register_calls("wide"), 2);
    f.backend
        .report_answers
        .lock()
        .unwrap()
        .push_back(Ok(crate::domain::activation::ReportResult::NotSubscribed));

    let answer = f
        .client
        .report_outcome(
            &ctx_of(GEAR),
            tenant(0xca),
            tenant(7).to_string(),
            key("wide"),
            ActivationOutcome::Success {
                applied_value: json!(1),
            },
        )
        .await
        .expect("answers");

    assert_eq!(answer, ReportResult::NotSubscribed);
    assert_eq!(f.backend.reports()[0].1.subscription_tenant, None);
    until("both handles to register the key again", || {
        f.backend.register_calls("wide") == 4
    })
    .await;
    until("the key to settle", || {
        is_registered(&first, "wide") && is_registered(&second, "wide")
    })
    .await;
}

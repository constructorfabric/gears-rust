//! Bindings through [`ClientHub`]: targets, cache, scopes, lifetime, waits and
//! plans. The lazy client is the one `#[toolkit::contract]` generates.

use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use futures_util::StreamExt as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::client_hub::BindingCheck;
use crate::discovery::{ClientEntry, ClientOptionsBlock};

#[toolkit_contract::contract(gear = "billing", version = "v1")]
trait BillingApi: Send + Sync {
    async fn id(&self) -> Result<usize, CanonicalError>;
    fn id_now(&self) -> Result<usize, CanonicalError>;
    #[streaming]
    fn ids(&self) -> Result<usize, CanonicalError>;
    #[streaming(open = fallible)]
    async fn ids_opened(&self) -> Result<usize, CanonicalError>;
}

/// Answers every method with its own number and counts the calls.
struct Billing {
    id: usize,
    calls: AtomicUsize,
    /// A client the provider keeps of another gear.
    peer: OnceLock<Arc<dyn BillingApi>>,
}

impl Billing {
    fn new(id: usize) -> Arc<Self> {
        Arc::new(Self {
            id,
            calls: AtomicUsize::new(0),
            peer: OnceLock::new(),
        })
    }

    fn call(&self) -> usize {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.id
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn stream(&self) -> BoxedStream<usize, CanonicalError> {
        Box::pin(futures_util::stream::iter([Ok(self.call())]))
    }
}

#[async_trait::async_trait]
impl BillingApi for Billing {
    async fn id(&self) -> Result<usize, CanonicalError> {
        Ok(self.call())
    }
    fn id_now(&self) -> Result<usize, CanonicalError> {
        Ok(self.call())
    }
    fn ids(&self) -> BoxedStream<usize, CanonicalError> {
        self.stream()
    }
    async fn ids_opened(&self) -> Result<BoxedStream<usize, CanonicalError>, CanonicalError> {
        Ok(self.stream())
    }
}

fn client(id: usize) -> Arc<dyn BillingApi> {
    Billing::new(id)
}

fn reason(err: &CanonicalError) -> &str {
    match err {
        CanonicalError::ServiceUnavailable { ctx, .. } => ctx.reason.as_deref().unwrap_or(""),
        _ => "",
    }
}

/// The answer of `client`, or the reason it is unavailable.
fn ask(client: &Arc<dyn BillingApi>) -> Result<usize, String> {
    client.id_now().map_err(|err| reason(&err).to_owned())
}

fn pending() -> Result<usize, String> {
    Err("BINDING_PENDING".to_owned())
}

fn expired() -> Result<usize, String> {
    Err("BINDING_EXPIRED".to_owned())
}

/// `gear`'s handle of what `dep` registers, without a runtime.
fn bound(hub: &ClientHub, gear: &str, dep: &'static str) -> Arc<dyn BillingApi> {
    let view = hub.for_gear(gear);
    view.install_binding::<dyn BillingApi>(dep).unwrap();
    view.bind::<dyn BillingApi>().unwrap()
}

fn plan_of(owner: &'static str, dep: &'static str, target: BindingTarget) -> BindingPlan {
    BindingPlan {
        owner,
        dep,
        contract: TypeId::of::<dyn BillingApi>(),
        name: "BillingApi",
        route: Ok((target, install::<dyn BillingApi>)),
    }
}

/// A hub during application `init` with these plans.
fn planned(plans: impl IntoIterator<Item = BindingPlan>) -> ClientHub {
    let hub = ClientHub::new();
    hub.plan_bindings(plans.into_iter().collect());
    hub
}

fn bind_error(hub: &ClientHub, gear: &str) -> String {
    let result = hub.for_gear(gear).bind::<dyn BillingApi>();
    result.err().expect("refused").to_string()
}

// ----- Targets and cache -----------------------------------------------------

#[tokio::test]
async fn every_method_reaches_the_provider_once_or_reports_it_pending() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");

    assert_eq!(reason(&handle.id().await.unwrap_err()), "BINDING_PENDING");
    assert_eq!(ask(&handle), pending());
    let items: Vec<_> = handle.ids().collect().await;
    assert!(
        matches!(items.as_slice(), [Err(err)] if reason(err) == "BINDING_PENDING"),
        "{items:?}"
    );
    let opened = handle.ids_opened().await.err().expect("pending");
    assert_eq!(reason(&opened), "BINDING_PENDING");

    let provider = Billing::new(7);
    hub.for_gear("billing")
        .register::<dyn BillingApi>(Arc::clone(&provider) as _);
    assert_eq!(handle.id().await.unwrap(), 7);
    assert_eq!(ask(&handle), Ok(7));
    assert_eq!(handle.ids().next().await.unwrap().unwrap(), 7);
    let mut opened = handle.ids_opened().await.unwrap();
    assert_eq!(opened.next().await.unwrap().unwrap(), 7);
    assert_eq!(provider.calls(), 4);
}

/// `get()` and the other lookups neither see a handle nor change because of it.
#[test]
fn a_handle_is_stable_and_seen_only_by_bind() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    let orders = hub.for_gear("orders");

    assert!(orders.get::<dyn BillingApi>().is_err());
    assert!(orders.try_get_local::<dyn BillingApi>().is_none());
    assert!(!orders.has_remote_proxy::<dyn BillingApi>());
    assert_eq!((hub.len(), hub.is_empty()), (0, true));

    let provider = client(1);
    hub.for_gear("billing")
        .register::<dyn BillingApi>(Arc::clone(&provider));
    let eager = orders.get::<dyn BillingApi>().unwrap();
    assert!(Arc::ptr_eq(&eager, &provider), "get() is still eager");
    let again = orders.bind::<dyn BillingApi>().unwrap();
    assert!(Arc::ptr_eq(&again, &handle));
}

/// Another gear, the process-wide hub or a proxy never stands in for the
/// provider the binding names.
#[test]
fn a_local_binding_accepts_only_its_provider_gear() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");

    hub.register_remote_proxy::<dyn BillingApi>(client(1));
    hub.for_gear("orders")
        .register_remote_proxy::<dyn BillingApi>(client(2));
    assert_eq!(ask(&handle), pending());
    hub.register::<dyn BillingApi>(client(3));
    assert_eq!(ask(&handle), pending());
    hub.for_gear("other").register::<dyn BillingApi>(client(4));
    assert_eq!(ask(&handle), pending());

    let billing = hub.for_gear("billing");
    billing.register::<dyn BillingApi>(client(5));
    assert_eq!(ask(&handle), Ok(5));
    // Displaced again: pending, not a call to another gear.
    hub.for_gear("other").register::<dyn BillingApi>(client(6));
    assert_eq!(ask(&handle), pending());
}

/// The old provider is kept alive here, so a stale cache would show.
#[test]
fn a_cached_target_follows_replacement_and_removal() {
    let hub = ClientHub::new();
    let billing = hub.for_gear("billing");
    let handle = bound(&hub, "orders", "billing");
    let (first, second) = (client(1), client(2));

    billing.register::<dyn BillingApi>(Arc::clone(&first));
    assert_eq!((ask(&handle), ask(&handle)), (Ok(1), Ok(1)));
    billing.register::<dyn BillingApi>(Arc::clone(&second));
    assert_eq!((ask(&handle), ask(&handle)), (Ok(2), Ok(2)));
    billing.remove::<dyn BillingApi>().unwrap();
    assert_eq!(ask(&handle), pending());
    billing.register::<dyn BillingApi>(Arc::clone(&first));
    assert_eq!(ask(&handle), Ok(1));
    billing.remove::<dyn BillingApi>().unwrap();

    // The cache held neither of them.
    assert_eq!(Arc::strong_count(&first), 1);
    assert_eq!(Arc::strong_count(&second), 1);
}

#[test]
fn a_cached_target_is_reached_without_a_lock() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    hub.for_gear("billing")
        .register::<dyn BillingApi>(client(1));
    assert_eq!(ask(&handle), Ok(1));

    // A lookup would block on the write lock: bound the wait.
    let answer = hub.with_registrations_locked(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = Arc::clone(&handle);
        let call = std::thread::spawn(move || tx.send(ask(&handle)));
        let answer = rx.recv_timeout(Duration::from_secs(5));
        (answer, call)
    });
    let (answer, call) = answer;
    assert_eq!(answer.expect("the cached call took a lock"), Ok(1));
    call.join().unwrap().unwrap();
}

#[test]
fn providers_that_hold_each_other_are_freed_with_the_hub() {
    let hub = planned([
        plan_of("a", "b", BindingTarget::Local("b")),
        plan_of("b", "a", BindingTarget::Local("a")),
    ]);
    let providers = [("a", "b", 1), ("b", "a", 2)].map(|(gear, peer, id)| {
        let view = hub.for_gear(gear);
        let provider = Billing::new(id);
        let handle = view.bind_scoped(&ClientScope::new(peer)).unwrap();
        assert!(provider.peer.set(handle).is_ok());
        let shared = Arc::clone(&provider) as Arc<dyn BillingApi>;
        view.register_scoped(ClientScope::new(gear), shared);
        provider
    });
    // Each handle now caches the other provider.
    let peers = providers.each_ref().map(|p| ask(p.peer.get().unwrap()));
    assert_eq!(peers, [Ok(2), Ok(1)]);

    let weak = providers.each_ref().map(Arc::downgrade);
    drop(providers);
    assert_eq!(weak.each_ref().map(std::sync::Weak::strong_count), [1, 1]);
    drop(hub);
    assert_eq!(weak.each_ref().map(std::sync::Weak::strong_count), [0, 0]);
}

// ----- The provider's own calls under a transport ----------------------------

#[test]
fn the_provider_calls_itself_and_its_peers_the_transport() {
    let hub = ClientHub::new();
    let billing = hub.for_gear("billing");
    let own = bound(&hub, "billing", "billing");
    let peers = [
        bound(&hub, "orders", "billing"),
        bound(&hub, "reports", "billing"),
    ];

    billing.register_with_local::<dyn BillingApi>(client(2), Ok(client(1)));
    assert_eq!(ask(&own), Ok(1));
    assert_eq!(peers.each_ref().map(ask), [Ok(2), Ok(2)]);
    // Eager lookups agree, and it is one registration.
    assert_eq!(ask(&billing.get::<dyn BillingApi>().unwrap()), Ok(1));
    assert_eq!(
        ask(&billing.try_get_local::<dyn BillingApi>().unwrap()),
        Ok(1)
    );
    assert_eq!(ask(&hub.get::<dyn BillingApi>().unwrap()), Ok(2));
    assert_eq!(hub.len(), 1);

    // Both halves are replaced and removed together.
    billing.register_with_local::<dyn BillingApi>(client(4), Ok(client(3)));
    assert_eq!((ask(&own), ask(&peers[0])), (Ok(3), Ok(4)));
    let removed = billing.remove::<dyn BillingApi>().unwrap();
    assert_eq!(ask(&removed), Ok(4), "remove returns the shared client");
    assert_eq!((ask(&own), ask(&peers[0])), (pending(), pending()));
}

#[test]
fn a_failed_local_client_never_becomes_a_remote_call() {
    let hub = ClientHub::new();
    let billing = hub.for_gear("billing");
    let own = bound(&hub, "billing", "billing");
    let peer = bound(&hub, "orders", "billing");
    // Even a proxy of its own is not used.
    billing.register_remote_proxy::<dyn BillingApi>(client(9));
    billing.check_own_client::<dyn BillingApi>().unwrap();

    billing.register_with_local::<dyn BillingApi>(client(2), Err(anyhow::anyhow!("no service")));
    assert_eq!(ask(&own), pending());
    assert!(billing.get::<dyn BillingApi>().is_err());
    assert!(billing.try_get_local::<dyn BillingApi>().is_none());
    let err = billing.check_own_client::<dyn BillingApi>().unwrap_err();
    assert!(err.to_string().contains("'billing'"), "{err}");

    assert_eq!(ask(&peer), Ok(2), "the peers keep the transport");
    hub.for_gear("orders")
        .check_own_client::<dyn BillingApi>()
        .unwrap();
}

/// Only the gear of the current registration has a local half.
#[test]
fn a_replaced_registration_takes_its_local_half_along() {
    let hub = ClientHub::new();
    let billing = hub.for_gear("billing");
    billing.register_with_local::<dyn BillingApi>(client(2), Ok(client(1)));
    hub.for_gear("other").register::<dyn BillingApi>(client(3));
    assert_eq!(ask(&billing.get::<dyn BillingApi>().unwrap()), Ok(3));
}

// ----- Own proxies and plans -------------------------------------------------

#[test]
fn two_consumers_keep_their_own_proxies() {
    let hub = planned([
        plan_of("orders", "billing", BindingTarget::OwnProxy),
        plan_of("reports", "billing", BindingTarget::OwnProxy),
    ]);
    let (orders, reports) = (hub.for_gear("orders"), hub.for_gear("reports"));
    let handles = [&orders, &reports].map(|view| view.bind::<dyn BillingApi>().unwrap());
    assert!(!Arc::ptr_eq(&handles[0], &handles[1]));

    // Nothing but the consumer's own proxy.
    hub.register_remote_proxy::<dyn BillingApi>(client(1));
    hub.for_gear("billing")
        .register::<dyn BillingApi>(client(2));
    orders.register_remote_proxy::<dyn BillingApi>(client(3));
    assert_eq!(handles.each_ref().map(ask), [Ok(3), pending()]);
    reports.register_remote_proxy::<dyn BillingApi>(client(4));
    assert_eq!(handles.each_ref().map(ask), [Ok(3), Ok(4)]);
    // A replaced proxy, for example one for another endpoint.
    orders.register_remote_proxy::<dyn BillingApi>(client(5));
    assert_eq!(handles.each_ref().map(ask), [Ok(5), Ok(4)]);
}

/// The options wiring read belong to the consumer's proxy that its handle
/// calls: per gear, apart from scoped clients, and replaced with the proxy.
#[test]
fn a_bound_proxy_and_the_options_of_its_wiring_stay_together() {
    /// As a generated wire fn whose client reads its options.
    fn wire(view: &ClientHub, id: usize, options: &ClientOptionsBlock) {
        let view = view.with_client_options(Some(options.clone()));
        let entry = ClientEntry::new(&view, "consumer", "billing", "BillingApi");
        assert!(entry.options::<dyn BillingApi>(&view).value().is_some());
        view.register_remote_proxy::<dyn BillingApi>(client(id));
    }
    let read = |view: &ClientHub, options| view.proxy_read_options::<dyn BillingApi>(options);
    let [small, large] =
        [1, 2].map(|size| ClientOptionsBlock::new(serde_json::json!({ "size": size })));

    let hub = planned([
        plan_of("orders", "billing", BindingTarget::OwnProxy),
        plan_of("reports", "billing", BindingTarget::OwnProxy),
    ]);
    let (orders, reports) = (hub.for_gear("orders"), hub.for_gear("reports"));
    let handles = [&orders, &reports].map(|view| view.bind::<dyn BillingApi>().unwrap());
    wire(&orders, 1, &small);
    wire(&reports, 2, &large);
    assert_eq!(handles.each_ref().map(ask), [Ok(1), Ok(2)]);
    assert!(read(&orders, &small) && !read(&orders, &large));
    assert!(read(&reports, &large) && !read(&reports, &small));
    assert!(!read(&hub, &small), "not process-wide");

    // The gear's own scoped client is another entry.
    let eu = ClientScope::new("eu");
    orders
        .register_scoped_remote_proxy::<dyn BillingApi>(eu.clone(), client(3))
        .unwrap();
    let scoped = orders.bind_scoped::<dyn BillingApi>(&eu).unwrap();
    assert_eq!((ask(&scoped), ask(&handles[0])), (Ok(3), Ok(1)));
    assert!(read(&orders, &small));

    // Replaced by a proxy with other options, then by one without any.
    wire(&orders, 4, &large);
    assert_eq!(ask(&handles[0]), Ok(4));
    assert!(read(&orders, &large) && !read(&orders, &small));
    orders.register_remote_proxy::<dyn BillingApi>(client(5));
    assert_eq!(handles.each_ref().map(ask), [Ok(5), Ok(2)]);
    assert!(!read(&orders, &large) && read(&reports, &large));

    hub.clear();
    assert_eq!(handles.each_ref().map(ask), [expired(), expired()]);
    assert!(!read(&reports, &large));
}

#[test]
fn a_target_bound_during_init_is_checked_after_its_step() {
    let hub = planned([
        plan_of("orders", "billing", BindingTarget::Local("billing")),
        plan_of("reports", "ledger", BindingTarget::OwnProxy),
        plan_of("idle", "nowhere", BindingTarget::Local("nowhere")),
    ]);
    let missing = |check| hub.missing_target(check).map(|m| (m.gear, m.detail));
    assert!(missing(BindingCheck::Registered).is_none(), "nothing bound");

    for gear in ["orders", "reports"] {
        hub.for_gear(gear).bind::<dyn BillingApi>().unwrap();
    }
    hub.end_init();
    let (gear, detail) = missing(BindingCheck::Registered).expect("not registered");
    assert_eq!(gear, "billing");
    assert!(detail.contains("'orders'"), "{detail}");
    hub.for_gear("billing")
        .register::<dyn BillingApi>(client(1));
    assert!(missing(BindingCheck::Registered).is_none());

    // `ledger` runs elsewhere: the consumer's own wiring is at fault.
    let (gear, detail) = missing(BindingCheck::Wired).expect("not wired");
    assert_eq!(gear, "reports");
    assert!(detail.contains("'ledger'"), "{detail}");
    hub.for_gear("reports")
        .register_remote_proxy::<dyn BillingApi>(client(2));
    assert!(missing(BindingCheck::Wired).is_none());
}

#[test]
fn a_first_bind_after_init_needs_its_target() {
    let hub = planned([plan_of(
        "orders",
        "billing",
        BindingTarget::Local("billing"),
    )]);
    hub.end_init();
    let err = bind_error(&hub, "orders");
    assert!(err.contains("'billing'") && err.contains("after"), "{err}");

    hub.for_gear("billing")
        .register::<dyn BillingApi>(client(1));
    let handle = hub.for_gear("orders").bind::<dyn BillingApi>().unwrap();
    assert_eq!(ask(&handle), Ok(1));
}

#[test]
fn bind_refuses_what_was_not_planned() {
    let unplanned = ClientHub::new();
    assert!(bind_error(&unplanned, "orders").contains("application `init`"));

    let refused = |owner, refusal| BindingPlan {
        route: Err(refusal),
        ..plan_of(owner, "billing", BindingTarget::OwnProxy)
    };
    let hub = planned([
        // One declaration linked twice is one plan.
        plan_of("orders", "billing", BindingTarget::Local("billing")),
        plan_of("orders", "billing", BindingTarget::Local("billing")),
        plan_of("torn", "billing", BindingTarget::Local("billing")),
        plan_of("torn", "ledger", BindingTarget::OwnProxy),
        refused("a", Refusal::SystemConsumer),
        refused("b", Refusal::SystemProvider),
        refused("c", Refusal::NoLazyClient),
        refused("d", Refusal::Undeclared),
    ]);
    hub.for_gear("orders").bind::<dyn BillingApi>().unwrap();
    for (gear, part) in [
        ("torn", "both 'billing' and 'ledger'"),
        ("a", "system gear 'a'"),
        ("b", "system gear 'billing'"),
        ("c", "no lazy client"),
        ("d", "#[toolkit::provides]"),
        ("stranger", "#[toolkit::consumes]"),
    ] {
        let err = bind_error(&hub, gear);
        assert!(err.contains(part), "{gear}: {err}");
    }
    let err = hub.bind::<dyn BillingApi>().err().unwrap().to_string();
    assert!(err.contains("process-wide hub"), "{err}");
}

#[test]
fn a_binding_keeps_its_first_target() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    let orders = hub.for_gear("orders");
    let err = orders
        .install_binding::<dyn BillingApi>("ledger")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("'billing'") && err.contains("'ledger'"),
        "{err}"
    );
    orders.install_binding::<dyn BillingApi>("billing").unwrap();
    hub.for_gear("ledger").register::<dyn BillingApi>(client(1));
    assert_eq!(ask(&handle), pending());
}

// ----- Scopes ----------------------------------------------------------------

#[test]
fn a_scoped_binding_uses_exactly_its_scope() {
    let hub = planned([
        plan_of("billing", "billing", BindingTarget::Local("billing")),
        plan_of("orders", "billing", BindingTarget::Local("billing")),
    ]);
    let (billing, orders) = (hub.for_gear("billing"), hub.for_gear("orders"));
    let (eu, us) = (ClientScope::new("eu"), ClientScope::new("us"));
    let own = billing.bind_scoped::<dyn BillingApi>(&eu).unwrap();
    let peer = orders.bind_scoped::<dyn BillingApi>(&eu).unwrap();
    let unscoped = orders.bind::<dyn BillingApi>().unwrap();

    billing.register::<dyn BillingApi>(client(1));
    billing.register_scoped::<dyn BillingApi>(us, client(2));
    hub.for_gear("other")
        .register_scoped::<dyn BillingApi>(eu.clone(), client(3));
    assert_eq!((ask(&own), ask(&peer)), (pending(), pending()));
    assert_eq!(ask(&unscoped), Ok(1));

    // Owner and peer of one scope under a transport.
    billing.register_scoped_with_local::<dyn BillingApi>(eu.clone(), client(5), Ok(client(4)));
    assert_eq!((ask(&own), ask(&peer)), (Ok(4), Ok(5)));
    let eager = |view: &ClientHub| ask(&view.get_scoped::<dyn BillingApi>(&eu).unwrap());
    assert_eq!((eager(&billing), eager(&orders)), (Ok(4), Ok(5)));

    // Replaced, then failed: the owner is unavailable, not remote.
    billing.register_scoped_with_local::<dyn BillingApi>(eu.clone(), client(7), Ok(client(6)));
    assert_eq!((ask(&own), ask(&peer)), (Ok(6), Ok(7)));
    billing.register_scoped_with_local::<dyn BillingApi>(
        eu.clone(),
        client(8),
        Err(anyhow::anyhow!("no service")),
    );
    assert_eq!((ask(&own), ask(&peer)), (pending(), Ok(8)));
    assert!(billing.try_get_scoped::<dyn BillingApi>(&eu).is_none());

    billing.remove_scoped::<dyn BillingApi>(&eu).unwrap();
    assert_eq!((ask(&own), ask(&peer)), (pending(), pending()));
    assert_eq!(ask(&unscoped), Ok(1));
}

#[test]
fn an_explicit_scoped_client_belongs_to_one_consumer_and_scope() {
    let hub = planned(
        ["orders", "reports"].map(|gear| plan_of(gear, "billing", BindingTarget::Local("billing"))),
    );
    let (orders, reports) = (hub.for_gear("orders"), hub.for_gear("reports"));
    let (eu, us) = (ClientScope::new("eu"), ClientScope::new("us"));
    orders
        .register_scoped_remote_proxy::<dyn BillingApi>(eu.clone(), client(1))
        .unwrap();
    let explicit = orders.bind_scoped::<dyn BillingApi>(&eu).unwrap();
    let local = [
        orders.bind_scoped::<dyn BillingApi>(&us).unwrap(),
        reports.bind_scoped::<dyn BillingApi>(&eu).unwrap(),
    ];
    assert_eq!(ask(&explicit), Ok(1));
    assert_eq!(local.each_ref().map(ask), [pending(), pending()]);
    // No other lookup sees it.
    assert!(orders.get::<dyn BillingApi>().is_err());
    assert!(orders.get_scoped::<dyn BillingApi>(&eu).is_err());

    let billing = hub.for_gear("billing");
    billing.register_scoped::<dyn BillingApi>(eu.clone(), client(2));
    billing.register_scoped::<dyn BillingApi>(us.clone(), client(3));
    assert_eq!(ask(&explicit), Ok(1), "the explicit client stays");
    assert_eq!(local.each_ref().map(ask), [Ok(3), Ok(2)]);

    // Another endpoint replaces it; a local binding cannot turn remote.
    orders
        .register_scoped_remote_proxy::<dyn BillingApi>(eu, client(4))
        .unwrap();
    assert_eq!(ask(&explicit), Ok(4));
    let err = orders
        .register_scoped_remote_proxy::<dyn BillingApi>(us, client(5))
        .unwrap_err()
        .to_string();
    assert!(err.contains("'us'") && err.contains("'billing'"), "{err}");
    assert_eq!(ask(&local[0]), Ok(3));
}

/// The gear registers its scoped client between the two steps of a first
/// `bind_scoped`: after it claimed its plan, before it installs the handle.
#[test]
fn a_scoped_client_registered_during_the_bind_is_used() {
    let installer: Installer = |hub, scope, target| {
        let eu = scope.clone().expect("scoped");
        hub.register_scoped_remote_proxy::<dyn BillingApi>(eu, client(1))?;
        install::<dyn BillingApi>(hub, scope, target)
    };
    let target = BindingTarget::Local("billing");
    let hub = planned([BindingPlan {
        route: Ok((target, installer)),
        ..plan_of("orders", "billing", target)
    }]);
    let handle = hub
        .for_gear("orders")
        .bind_scoped::<dyn BillingApi>(&ClientScope::new("eu"))
        .unwrap();
    assert_eq!(ask(&handle), Ok(1));
    // Startup does not ask for the in-process client it replaced.
    assert!(hub.missing_target(BindingCheck::Registered).is_none());
}

/// The same with real threads: the scoped client is refused or used.
#[test]
fn concurrent_scoped_bind_and_client_agree_on_the_target() {
    let eu = ClientScope::new("eu");
    for _ in 0..2000 {
        let hub = planned([plan_of(
            "orders",
            "billing",
            BindingTarget::Local("billing"),
        )]);
        hub.for_gear("billing")
            .register_scoped::<dyn BillingApi>(eu.clone(), client(2));
        let orders = hub.for_gear("orders");
        let start = std::sync::Barrier::new(2);
        let (handle, registered) = std::thread::scope(|threads| {
            let bind = threads.spawn(|| {
                start.wait();
                orders.bind_scoped::<dyn BillingApi>(&eu).unwrap()
            });
            start.wait();
            let registered =
                orders.register_scoped_remote_proxy::<dyn BillingApi>(eu.clone(), client(1));
            (bind.join().unwrap(), registered)
        });
        assert_eq!(ask(&handle), Ok(if registered.is_ok() { 1 } else { 2 }));
    }
}

/// Consumer wiring creates no scoped proxy, so a remote provider needs an
/// explicit one, and the unscoped one does not stand in.
#[test]
fn a_scoped_binding_to_a_remote_provider_needs_its_own_client() {
    let hub = planned([plan_of("orders", "billing", BindingTarget::OwnProxy)]);
    let orders = hub.for_gear("orders");
    let handle = orders
        .bind_scoped::<dyn BillingApi>(&ClientScope::new("eu"))
        .unwrap();
    orders.register_remote_proxy::<dyn BillingApi>(client(1));
    assert_eq!(ask(&handle), pending());
    // Its gear registers it in `init`, so it is checked right after.
    let missing = hub.missing_target(BindingCheck::Registered).unwrap();
    assert_eq!(missing.gear, "orders");
    assert!(missing.detail.contains("'eu'"), "{}", missing.detail);
    assert!(hub.missing_target(BindingCheck::Wired).is_none());

    for result in [
        hub.bind_scoped::<dyn BillingApi>(&ClientScope::new("eu"))
            .map(drop),
        hub.register_scoped_remote_proxy::<dyn BillingApi>(ClientScope::new("eu"), client(2)),
    ] {
        let err = result.unwrap_err().to_string();
        assert!(err.contains("process-wide hub"), "{err}");
    }
}

// ----- Lifetime --------------------------------------------------------------

#[test]
fn a_handle_expires_with_the_runtime_or_the_hub() {
    let hub = planned([plan_of(
        "orders",
        "billing",
        BindingTarget::Local("billing"),
    )]);
    let handle = hub.for_gear("orders").bind::<dyn BillingApi>().unwrap();
    let provider = client(1);
    hub.for_gear("billing")
        .register::<dyn BillingApi>(Arc::clone(&provider));
    assert_eq!(ask(&handle), Ok(1));

    hub.retire_bindings();
    assert_eq!(ask(&handle), expired());
    assert!(bind_error(&hub, "orders").contains("shut down"));
    assert!(hub.get::<dyn BillingApi>().is_ok(), "get() is unaffected");
    drop(hub);
    assert_eq!(Arc::strong_count(&provider), 1, "the handle holds nothing");

    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    hub.for_gear("billing").register::<dyn BillingApi>(provider);
    assert_eq!(ask(&handle), Ok(1));
    drop(hub);
    assert_eq!(ask(&handle), expired());
}

/// The runtime shuts down between the two steps of a first `bind`: after it
/// claimed its plan, before or after it installs the handle.
#[test]
fn a_bind_that_races_shutdown_leaves_no_live_handle() {
    let before: Installer = |hub, scope, target| {
        hub.retire_bindings();
        install::<dyn BillingApi>(hub, scope, target)
    };
    let after: Installer = |hub, scope, target| {
        install::<dyn BillingApi>(hub, scope, target)?;
        hub.retire_bindings();
        Ok(())
    };
    for installer in [before, after] {
        for scope in [None, Some(ClientScope::new("eu"))] {
            let target = BindingTarget::Local("billing");
            let hub = planned([BindingPlan {
                route: Ok((target, installer)),
                ..plan_of("orders", "billing", target)
            }]);
            let orders = hub.for_gear("orders");
            let bind = || match &scope {
                None => orders.bind::<dyn BillingApi>(),
                Some(scope) => orders.bind_scoped::<dyn BillingApi>(scope),
            };
            assert!(bind().is_err());
            // It must not find a handle the first one left behind.
            let again = bind().err().expect("refused").to_string();
            assert!(again.contains("shut down"), "{again}");
            let direct = orders.install_binding::<dyn BillingApi>("billing");
            assert!(direct.unwrap_err().to_string().contains("shut down"));
        }
    }
}

/// The same with real threads: whatever `bind` returned is expired afterwards.
#[test]
fn concurrent_binds_and_shutdown_leave_only_expired_handles() {
    const GEARS: [&str; 4] = ["a", "b", "c", "d"];
    for _ in 0..200 {
        let hub = planned(GEARS.map(|g| plan_of(g, "billing", BindingTarget::Local("billing"))));
        hub.for_gear("billing")
            .register::<dyn BillingApi>(client(1));
        let start = std::sync::Barrier::new(GEARS.len() + 1);
        let returned: Vec<_> = std::thread::scope(|threads| {
            let binds = GEARS.map(|gear| {
                let (view, start) = (hub.for_gear(gear), &start);
                threads.spawn(move || {
                    start.wait();
                    view.bind::<dyn BillingApi>().ok()
                })
            });
            start.wait();
            hub.retire_bindings();
            let results = binds.map(|bind| bind.join().unwrap());
            results.into_iter().flatten().collect()
        });
        for handle in &returned {
            assert_eq!(ask(handle), expired());
        }
        for gear in GEARS {
            assert!(bind_error(&hub, gear).contains("shut down"));
        }
    }
}

#[test]
fn a_cleared_hub_can_be_bound_again() {
    let hub = ClientHub::new();
    let old = bound(&hub, "orders", "billing");
    hub.clear();
    let new = bound(&hub, "orders", "billing");
    hub.for_gear("billing")
        .register::<dyn BillingApi>(client(1));
    assert_eq!((ask(&old), ask(&new)), (expired(), Ok(1)));
}

/// A client may use the hub while it is dropped.
#[test]
fn a_dropped_client_can_use_the_hub() {
    struct UsesHub(std::sync::Weak<ClientHub>);
    impl Drop for UsesHub {
        fn drop(&mut self) {
            if let Some(hub) = self.0.upgrade() {
                hub.register::<str>(Arc::from("dropped"));
                hub.register_scoped::<str>(ClientScope::new("s"), Arc::from("dropped"));
                hub.register_remote_proxy::<str>(Arc::from("dropped"));
                hub.for_gear("orders")
                    .register_scoped_remote_proxy::<str>(
                        ClientScope::new("s"),
                        Arc::from("dropped"),
                    )
                    .unwrap();
            }
        }
    }
    let hub = Arc::new(ClientHub::new());
    let new = || Arc::new(UsesHub(Arc::downgrade(&hub)));
    let scope = ClientScope::new("s");
    for _ in 0..2 {
        hub.register(new());
        hub.register_with_local(new(), Ok(new()));
        hub.register_scoped(scope.clone(), new());
        hub.register_remote_proxy(new());
        hub.for_gear("orders")
            .register_scoped_remote_proxy(scope.clone(), new())
            .unwrap();
    }
    drop(hub.remove::<UsesHub>());
    drop(hub.remove_scoped::<UsesHub>(&scope));
    hub.register(new());
    hub.clear();
}

// ----- Waiting ---------------------------------------------------------------

async fn within(
    client: Arc<dyn BillingApi>,
    limit: Duration,
    cancel: CancellationToken,
) -> Result<usize, String> {
    with_binding_deadline(Instant::now() + limit, cancel, client.id())
        .await
        .map_err(|err| reason(&err).to_owned())
}

const LONG: Duration = Duration::from_secs(10);
const SECOND: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn a_call_waits_only_within_a_deadline() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    let start = Instant::now();
    assert_eq!(reason(&handle.id().await.unwrap_err()), "BINDING_PENDING");
    // A synchronous method cannot wait, also within a deadline.
    let sync = with_binding_deadline(start + LONG, CancellationToken::new(), async {
        handle.id_now()
    });
    assert_eq!(reason(&sync.await.unwrap_err()), "BINDING_PENDING");
    assert_eq!(Instant::now(), start);

    let limit = Duration::from_millis(100);
    let call = within(handle, limit, CancellationToken::new());
    assert_eq!(call.await, Err("BINDING_DEADLINE_EXCEEDED".to_owned()));
    assert_eq!(Instant::now() - start, limit);
}

#[tokio::test(start_paused = true)]
async fn a_registration_ends_every_wait_and_is_called_once_per_call() {
    const CALLS: usize = 50;
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    let calls: Vec<_> = (0..CALLS)
        .map(|_| tokio::spawn(within(Arc::clone(&handle), LONG, CancellationToken::new())))
        .collect();
    tokio::time::sleep(SECOND).await;
    // Another gear's registration wakes them for nothing.
    hub.register::<dyn BillingApi>(client(1));
    tokio::time::sleep(SECOND).await;
    assert!(calls.iter().all(|call| !call.is_finished()));

    let provider = Billing::new(5);
    hub.for_gear("billing")
        .register::<dyn BillingApi>(Arc::clone(&provider) as _);
    for call in calls {
        assert_eq!(call.await.unwrap(), Ok(5));
    }
    assert_eq!(provider.calls(), CALLS);
}

#[tokio::test(start_paused = true)]
async fn cancellation_shutdown_and_a_dropped_hub_end_a_wait() {
    type End = fn(ClientHub, CancellationToken);
    let cases: [(&str, End); 3] = [
        ("BINDING_CANCELLED", |hub, cancel| {
            cancel.cancel();
            // Dropped later than the wait ends.
            tokio::spawn(async move {
                tokio::time::sleep(LONG).await;
                drop(hub);
            });
        }),
        ("BINDING_EXPIRED", |hub, _| {
            hub.retire_bindings();
            tokio::spawn(async move {
                tokio::time::sleep(LONG).await;
                drop(hub);
            });
        }),
        ("BINDING_EXPIRED", |hub, _| drop(hub)),
    ];
    for (expected, end) in cases {
        let hub = ClientHub::new();
        let cancel = CancellationToken::new();
        let handle = bound(&hub, "orders", "billing");
        let start = Instant::now();
        let call = tokio::spawn(within(handle, LONG, cancel.clone()));
        tokio::time::sleep(SECOND).await;
        assert!(!call.is_finished());
        end(hub, cancel);
        assert_eq!(call.await.unwrap(), Err(expected.to_owned()));
        assert_eq!(Instant::now() - start, SECOND);
    }
}

#[tokio::test(start_paused = true)]
async fn a_spent_or_cancelled_deadline_never_starts_the_call() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    let provider = Billing::new(1);
    hub.for_gear("billing")
        .register::<dyn BillingApi>(Arc::clone(&provider) as _);

    let spent = within(
        Arc::clone(&handle),
        Duration::ZERO,
        CancellationToken::new(),
    );
    assert_eq!(spent.await, Err("BINDING_DEADLINE_EXCEEDED".to_owned()));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        within(handle, LONG, cancel).await,
        Err("BINDING_CANCELLED".to_owned())
    );
    assert_eq!(provider.calls(), 0);
}

/// A task without budget left is scheduled again before anything is polled. If
/// the call ends in between, it was never started.
#[tokio::test(start_paused = true)]
async fn a_call_that_ends_before_its_first_poll_was_not_started() {
    for (cancelled, expected) in [
        (true, "BINDING_CANCELLED"),
        (false, "BINDING_DEADLINE_EXCEEDED"),
    ] {
        let started = AtomicBool::new(false);
        let cancel = CancellationToken::new();
        let operation = async {
            started.store(true, Ordering::SeqCst);
            std::future::pending::<Result<(), CanonicalError>>().await
        };
        let deadline = Instant::now() + SECOND;
        let mut call = std::pin::pin!(with_binding_deadline(deadline, cancel.clone(), operation));
        while tokio::task::coop::has_budget_remaining() {
            tokio::task::coop::consume_budget().await;
        }
        assert!(futures_util::poll!(call.as_mut()).is_pending());
        if cancelled {
            cancel.cancel();
        } else {
            tokio::time::advance(SECOND).await;
        }
        assert_eq!(reason(&call.await.unwrap_err()), expected);
        assert!(!started.load(Ordering::SeqCst));
    }
}

/// Once a target was handed out the call may have executed, whatever it waits
/// for afterwards.
#[tokio::test(start_paused = true)]
async fn an_interrupted_call_reports_an_unknown_outcome() {
    let hub = ClientHub::new();
    let ready = bound(&hub, "orders", "billing");
    let missing = bound(&hub, "reports", "ledger");
    hub.for_gear("billing")
        .register::<dyn BillingApi>(client(1));

    let run = |cancel: CancellationToken, first: bool| {
        let (ready, missing) = (Arc::clone(&ready), Arc::clone(&missing));
        with_binding_deadline(Instant::now() + LONG, cancel, async move {
            if first {
                // As a provider that calls another gear in turn.
                ready.id().await?;
                missing.id().await
            } else {
                // A client this module knows nothing about.
                std::future::pending::<Result<usize, CanonicalError>>().await
            }
        })
    };
    for first in [true, false] {
        let err = run(CancellationToken::new(), first).await.unwrap_err();
        assert_eq!(reason(&err), "CALL_DEADLINE_OUTCOME_UNKNOWN");
        let cancel = CancellationToken::new();
        let (result, ()) = tokio::join!(run(cancel.clone(), first), async {
            tokio::time::sleep(SECOND).await;
            cancel.cancel();
        });
        assert_eq!(
            reason(&result.unwrap_err()),
            "CALL_CANCELLED_OUTCOME_UNKNOWN"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_nested_deadline_only_shortens_the_outer_one() {
    let hub = ClientHub::new();
    let handle = bound(&hub, "orders", "billing");
    let short = Duration::from_millis(100);
    for (outer, inner) in [(short, LONG), (LONG, short)] {
        let start = Instant::now();
        let err = with_binding_deadline(
            start + outer,
            CancellationToken::new(),
            with_binding_deadline(start + inner, CancellationToken::new(), handle.id()),
        )
        .await
        .unwrap_err();
        assert_eq!(reason(&err), "BINDING_DEADLINE_EXCEEDED");
        assert_eq!(Instant::now() - start, short);
    }
}

// ----- Planning --------------------------------------------------------------

/// Has no `LazyContract`.
trait PlainApi: Send + Sync {}

/// A contract whose result borrows from the provider cannot be forwarded.
#[toolkit_contract::contract(gear = "billing", version = "v1")]
trait BorrowingApi: Send + Sync {
    fn name(&self) -> Result<&str, CanonicalError>;
}

#[test]
fn the_probe_finds_an_installer_only_for_a_lazy_contract() {
    #[allow(unused_imports)]
    use ProbeFallback as _;
    assert!(Probe::<dyn BillingApi>::INSTALL.is_some());
    assert!(Probe::<dyn PlainApi>::INSTALL.is_none());
    assert!(Probe::<dyn BorrowingApi>::INSTALL.is_none());
}

struct BillingGear;
struct ImpostorGear;

const DEMAND: BindingDemand = BindingDemand {
    owner_gear: "orders",
    dep_gear: "billing",
    contract: type_id_of::<dyn BillingApi>,
    name: "BillingApi",
    install: Some(install::<dyn BillingApi>),
};
const PROVIDES: ProviderRegistration = ProviderRegistration {
    provider: type_id_of::<BillingGear>,
    contract: type_id_of::<dyn BillingApi>,
    config_key: "billing_api",
    local: true,
};

/// The route planned for `demand` when `billing` runs as `provider`.
fn route(
    demand: &'static BindingDemand,
    declared: &'static ProviderRegistration,
    provider: Option<InProcess>,
    transport_wired: bool,
) -> Result<BindingTarget, Refusal> {
    let gear = |name: &str| match name {
        "orders" => Some(InProcess::Application(TypeId::of::<()>())),
        "billing" => provider,
        _ => None,
    };
    let wired = |gear: &str, key: &str| {
        assert_eq!((gear, key), ("billing", "billing_api"));
        transport_wired
    };
    let plans = plan(&[demand], &[declared], &gear, &wired);
    let [plan] = plans.as_slice() else {
        panic!("one plan per demand of a gear here")
    };
    plan.route.map(|(target, _)| target)
}

fn app<G: 'static>() -> InProcess {
    InProcess::Application(TypeId::of::<G>())
}

#[test]
fn a_plan_follows_the_declarations() {
    static OTHER_CONTRACT: ProviderRegistration = ProviderRegistration {
        contract: type_id_of::<dyn PlainApi>,
        ..PROVIDES
    };
    static GRPC_ONLY: ProviderRegistration = ProviderRegistration {
        local: false,
        ..PROVIDES
    };
    static NO_CLIENT: BindingDemand = BindingDemand {
        install: None,
        ..DEMAND
    };
    let local = Ok(BindingTarget::Local("billing"));
    let own = Ok(BindingTarget::OwnProxy);
    let billing = Some(app::<BillingGear>());

    assert_eq!(route(&DEMAND, &PROVIDES, billing, false), local);
    assert_eq!(route(&DEMAND, &PROVIDES, None, false), own);
    // Without `local` a client is registered here only for a configured
    // transport.
    assert_eq!(route(&DEMAND, &GRPC_ONLY, billing, false), own);
    assert_eq!(route(&DEMAND, &GRPC_ONLY, billing, true), local);

    let undeclared = Err(Refusal::Undeclared);
    assert_eq!(
        route(&DEMAND, &PROVIDES, Some(app::<ImpostorGear>()), false),
        undeclared
    );
    assert_eq!(route(&DEMAND, &OTHER_CONTRACT, billing, false), undeclared);
    assert_eq!(
        route(&DEMAND, &PROVIDES, Some(InProcess::System), false),
        Err(Refusal::SystemProvider)
    );
    assert_eq!(
        route(&NO_CLIENT, &PROVIDES, billing, false),
        Err(Refusal::NoLazyClient)
    );
}

#[test]
fn a_plan_belongs_to_an_application_gear_of_this_process() {
    let plans = |owner: Option<InProcess>| {
        let gear = |name: &str| if name == "orders" { owner } else { None };
        plan(&[&DEMAND], &[&PROVIDES], &gear, &|_, _| false)
    };
    assert!(plans(None).is_empty());
    let system = plans(Some(InProcess::System));
    assert!(matches!(
        system.as_slice(),
        [BindingPlan {
            route: Err(Refusal::SystemConsumer),
            ..
        }]
    ));
}

//! Tests for [`TenantLifecycleDispatcher`].
//!
//! Pins the contract the gear relies on:
//!
//!   * every registered hook is asked; a blocker refuses the delete (the
//!     first in instance-id order is shown), and no hook at all means nothing
//!     blocks;
//!   * each hook runs under its own timeout, concurrently with the others, so
//!     a hung hook cannot starve the hooks after it, in either path;
//!   * a hook that is registered but unreachable, fails, panics or times out
//!     is `service_unavailable` (never "owns nothing"), with a fixed detail;
//!   * a hook that registers later is picked up, since nothing is cached;
//!   * the cleanup hook runs every hook even after one fails, and maps the
//!     strongest failure onto the hard-delete pipeline's `HookError`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use account_management_sdk::{
    TenantDeletionBlocker, TenantLifecycleHookError, TenantLifecycleHookSpecV1,
    TenantLifecycleHookV1,
};
use async_trait::async_trait;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::{FAILED_DETAIL, TenantLifecycleDispatcher, UNAVAILABLE_DETAIL};
use crate::domain::error::DomainError;
use crate::domain::tenant::hooks::HookError;
use crate::domain::tenant::resource_checker::ResourceOwnershipChecker;

/// Scripted hook: fixed answers for both methods, an optional delay, and a
/// count of the calls it received.
struct ScriptedHook {
    blocker: Result<Option<TenantDeletionBlocker>, TenantLifecycleHookError>,
    cleanup: Result<(), TenantLifecycleHookError>,
    delay: Duration,
    panics: bool,
    calls: AtomicUsize,
}

impl ScriptedHook {
    /// A hook that reports `blocker` (`None`: owns nothing) and cleans up.
    fn answering(blocker: Option<&str>) -> Self {
        Self {
            blocker: Ok(blocker.map(TenantDeletionBlocker::new)),
            cleanup: Ok(()),
            delay: Duration::ZERO,
            panics: false,
            calls: AtomicUsize::new(0),
        }
    }

    fn cleaning_up(cleanup: Result<(), TenantLifecycleHookError>) -> Self {
        Self {
            cleanup,
            ..Self::answering(None)
        }
    }
}

#[async_trait]
impl TenantLifecycleHookV1 for ScriptedHook {
    async fn find_blocker(
        &self,
        _tenant_id: Uuid,
    ) -> Result<Option<TenantDeletionBlocker>, TenantLifecycleHookError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        assert!(!self.panics, "scripted hook panic");
        self.blocker.clone()
    }

    async fn cleanup_tenant(&self, _tenant_id: Uuid) -> Result<(), TenantLifecycleHookError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        assert!(!self.panics, "scripted hook panic");
        self.cleanup.clone()
    }
}

/// A hub and a catalogue for a test; hooks are added with [`Harness::add`].
struct Harness {
    hub: Arc<ClientHub>,
    registry: Arc<MockTypesRegistry>,
}

impl Harness {
    fn new() -> Self {
        Self {
            hub: Arc::new(ClientHub::new()),
            registry: Arc::new(MockTypesRegistry::new()),
        }
    }

    /// Advertise an instance named `segment`, and bind `hook` under it when
    /// given (`None`: published but not bound yet). Returns its instance id.
    fn add(&self, segment: &str, hook: Option<Arc<ScriptedHook>>) -> String {
        let (id, instance) =
            PluginV1::<TenantLifecycleHookSpecV1>::build_registration(segment, "acme", 0)
                .expect("build_registration must succeed for the marker spec");
        let id = id.as_ref().to_owned();
        self.registry.seed(&id, instance);
        if let Some(hook) = hook {
            self.bind(&id, hook);
        }
        id
    }

    fn bind(&self, id: &str, hook: Arc<ScriptedHook>) {
        let hook: Arc<dyn TenantLifecycleHookV1> = hook;
        self.hub
            .register_scoped::<dyn TenantLifecycleHookV1>(ClientScope::gts_id(id), hook);
    }

    fn dispatcher(&self) -> Arc<TenantLifecycleDispatcher> {
        Arc::new(
            TenantLifecycleDispatcher::new(Arc::clone(&self.hub), Arc::clone(&self.registry) as _)
                .with_timeouts(Duration::from_millis(50), Duration::from_millis(50)),
        )
    }
}

fn tenant() -> Uuid {
    Uuid::from_u128(0x7E7A)
}

#[tokio::test]
async fn no_hooks_means_nothing_blocks_and_nothing_to_clean() {
    let harness = Harness::new();
    let dispatcher = harness.dispatcher();
    assert_eq!(dispatcher.find_blocker(tenant()).await.unwrap(), None);
    dispatcher.cleanup_hook()(tenant())
        .await
        .expect("nothing to clean");
}

#[tokio::test]
async fn every_hook_is_asked_and_the_first_blocker_in_instance_order_is_shown() {
    let harness = Harness::new();
    let first = Arc::new(ScriptedHook::answering(None));
    let second = Arc::new(ScriptedHook::answering(Some("a live resource remains")));
    let third = Arc::new(ScriptedHook::answering(Some("another blocker")));
    harness.add("acme.test._.a.v1", Some(Arc::clone(&first)));
    harness.add("acme.test._.b.v1", Some(Arc::clone(&second)));
    harness.add("acme.test._.c.v1", Some(Arc::clone(&third)));

    assert_eq!(
        harness
            .dispatcher()
            .find_blocker(tenant())
            .await
            .unwrap()
            .as_deref(),
        Some("a live resource remains")
    );
    for hook in [first, second, third] {
        assert_eq!(hook.calls.load(Ordering::SeqCst), 1, "every hook is asked");
    }
}

/// A hook that hangs first in instance-id order neither delays nor hides the
/// answer of a hook after it: each has its own timeout, and a blocker refuses
/// the delete whatever another hook did.
#[tokio::test(start_paused = true)]
async fn a_hung_hook_does_not_hide_a_later_blocker() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.a.v1",
        Some(Arc::new(ScriptedHook {
            delay: Duration::from_secs(3600),
            ..ScriptedHook::answering(None)
        })),
    );
    harness.add(
        "acme.test._.b.v1",
        Some(Arc::new(ScriptedHook::answering(Some(
            "a live resource remains",
        )))),
    );

    assert_eq!(
        harness
            .dispatcher()
            .find_blocker(tenant())
            .await
            .expect("a blocker refuses even when another hook timed out")
            .as_deref(),
        Some("a live resource remains")
    );
}

#[tokio::test]
async fn a_hook_registered_without_a_client_is_unavailable_not_owns_nothing() {
    let harness = Harness::new();
    let id = harness.add("acme.test._.late.v1", None);
    let dispatcher = harness.dispatcher();
    let err = dispatcher
        .find_blocker(tenant())
        .await
        .expect_err("an unreachable hook must not read as 'owns nothing'");
    assert!(
        matches!(&err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    // Neither the cause nor the hook instance reaches the caller.
    assert!(err.to_string().contains(UNAVAILABLE_DETAIL), "{err}");
    assert!(!err.to_string().contains(&id), "{err}");
    assert!(matches!(
        dispatcher.cleanup_hook()(tenant()).await,
        Err(HookError::Retryable { .. })
    ));

    // Nothing is cached: once the gear binds its client, the next call asks it.
    harness.bind(&id, Arc::new(ScriptedHook::answering(Some("x"))));
    assert_eq!(
        dispatcher.find_blocker(tenant()).await.unwrap().as_deref(),
        Some("x")
    );
}

#[tokio::test]
async fn a_failing_hook_is_unavailable_with_a_fixed_detail() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.failing.v1",
        Some(Arc::new(ScriptedHook {
            blocker: Err(TenantLifecycleHookError::Retryable {
                detail: "db down".into(),
            }),
            ..ScriptedHook::answering(None)
        })),
    );
    let err = harness
        .dispatcher()
        .find_blocker(tenant())
        .await
        .expect_err("failure");
    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    // The hook's own text is only safe to log; the caller gets a fixed one.
    assert!(err.to_string().contains(FAILED_DETAIL), "{err}");
    assert!(!err.to_string().contains("db down"), "{err}");
}

#[tokio::test]
async fn a_panicking_hook_is_contained() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.panics.v1",
        Some(Arc::new(ScriptedHook {
            panics: true,
            ..ScriptedHook::answering(None)
        })),
    );
    let dispatcher = harness.dispatcher();
    assert!(matches!(
        dispatcher.find_blocker(tenant()).await,
        Err(DomainError::ServiceUnavailable { .. })
    ));
    assert!(matches!(
        dispatcher.cleanup_hook()(tenant()).await,
        Err(HookError::Terminal { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_slow_hook_times_out_as_unavailable() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.slow.v1",
        Some(Arc::new(ScriptedHook {
            delay: Duration::from_secs(60),
            ..ScriptedHook::answering(None)
        })),
    );
    let dispatcher = harness.dispatcher();
    let err = dispatcher
        .find_blocker(tenant())
        .await
        .expect_err("timeout");
    assert!(err.to_string().contains("timeout"), "{err}");
    assert!(matches!(
        dispatcher.cleanup_hook()(tenant()).await,
        Err(HookError::Retryable { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn hung_discovery_is_unavailable_within_the_budget() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.ok.v1",
        Some(Arc::new(ScriptedHook::answering(None))),
    );
    harness
        .registry
        .inject(Fault::on(Call::List).delay(Duration::from_secs(3600)));
    let dispatcher = harness.dispatcher();
    assert!(matches!(
        dispatcher.find_blocker(tenant()).await,
        Err(DomainError::ServiceUnavailable { .. })
    ));
    assert!(matches!(
        dispatcher.cleanup_hook()(tenant()).await,
        Err(HookError::Retryable { .. })
    ));
}

#[tokio::test]
async fn cleanup_runs_every_hook_and_terminal_wins() {
    let harness = Harness::new();
    let retryable = Arc::new(ScriptedHook::cleaning_up(Err(
        TenantLifecycleHookError::Retryable {
            detail: "db down".into(),
        },
    )));
    let terminal = Arc::new(ScriptedHook::cleaning_up(Err(
        TenantLifecycleHookError::Terminal {
            detail: "cannot delete".into(),
        },
    )));
    let ok = Arc::new(ScriptedHook::cleaning_up(Ok(())));
    harness.add("acme.test._.a.v1", Some(Arc::clone(&retryable)));
    harness.add("acme.test._.b.v1", Some(Arc::clone(&terminal)));
    harness.add("acme.test._.c.v1", Some(Arc::clone(&ok)));

    let err = harness.dispatcher().cleanup_hook()(tenant())
        .await
        .expect_err("two hooks failed");
    assert!(matches!(err, HookError::Terminal { .. }), "{err:?}");
    for hook in [retryable, terminal, ok] {
        assert_eq!(hook.calls.load(Ordering::SeqCst), 1, "every hook runs");
    }
}

#[tokio::test]
async fn cleanup_retryable_alone_defers() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.a.v1",
        Some(Arc::new(ScriptedHook::cleaning_up(Err(
            TenantLifecycleHookError::Retryable {
                detail: "db down".into(),
            },
        )))),
    );
    assert!(matches!(
        harness.dispatcher().cleanup_hook()(tenant()).await,
        Err(HookError::Retryable { .. })
    ));
}

/// A hook that hangs first in instance-id order must not starve the hooks
/// after it: they still run to completion on every attempt, and two hung
/// hooks cost one timeout, not two, because they run concurrently.
#[tokio::test(start_paused = true)]
async fn a_hung_hook_does_not_starve_later_cleanups() {
    let harness = Harness::new();
    let hung = || {
        Arc::new(ScriptedHook {
            delay: Duration::from_secs(3600),
            ..ScriptedHook::cleaning_up(Ok(()))
        })
    };
    let later = Arc::new(ScriptedHook::cleaning_up(Ok(())));
    harness.add("acme.test._.a.v1", Some(hung()));
    harness.add("acme.test._.b.v1", Some(hung()));
    harness.add("acme.test._.c.v1", Some(Arc::clone(&later)));
    let dispatcher = harness.dispatcher();

    let started = tokio::time::Instant::now();
    let err = dispatcher.cleanup_hook()(tenant())
        .await
        .expect_err("the hung hooks time out");
    assert!(matches!(err, HookError::Retryable { .. }), "{err:?}");
    assert_eq!(
        later.calls.load(Ordering::SeqCst),
        1,
        "the hook after the hung ones still runs"
    );
    // The harness gives each hook 50 ms; run one after another, the two hung
    // hooks would take 100 ms.
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "hooks run concurrently: {:?}",
        started.elapsed()
    );
}

/// A broken hook registration is a fault of the deployment, not of the
/// tenant, so the cleanup defers the tenant instead of parking it: once the
/// registration is fixed, the sweep recovers without a manual reset per row.
#[tokio::test]
async fn a_broken_hook_registration_defers_the_cleanup_instead_of_parking() {
    let harness = Harness::new();
    harness.add(
        "acme.test._.ok.v1",
        Some(Arc::new(ScriptedHook::cleaning_up(Ok(())))),
    );
    // Registered under a valid instance id, but the document is not a hook
    // instance (no vendor or priority), so discovery cannot parse it.
    let broken = TenantLifecycleHookSpecV1::gts_make_instance_id("acme.test._.broken.v1");
    harness.registry.seed(
        broken.as_ref(),
        serde_json::json!({ "id": broken.as_ref() }),
    );

    let err = harness.dispatcher().cleanup_hook()(tenant())
        .await
        .expect_err("discovery fails");
    match err {
        HookError::Retryable { detail } => {
            assert!(detail.contains("does not parse"), "{detail}");
        }
        other @ HookError::Terminal { .. } => panic!("parked: {other:?}"),
    }
}

use std::future::Future;
use std::task::{Context, Waker};
use std::time::Duration;

use event_broker_sdk::backend::Phase;
use tokio::sync::watch;

use super::Startup;
use crate::domain::backend::Name;

/// Bounds a wait that is expected to end.
const BOUND: Duration = Duration::from_secs(5);

fn name(raw: &str) -> Name {
    Name::parse(raw).expect("a valid registry name")
}

/// `audit` and `main`, in name order, neither started, with what publishes
/// each one's phase.
fn two_entries() -> (Startup, watch::Sender<Phase>, watch::Sender<Phase>) {
    let (audit, audit_phase) = watch::channel(Phase::Starting);
    let (main, main_phase) = watch::channel(Phase::Starting);
    let startup = Startup::new(vec![
        (name("audit"), audit_phase),
        (name("main"), main_phase),
    ]);
    (startup, audit, main)
}

#[test]
fn a_registry_has_started_only_once_every_entry_has() {
    let (startup, audit, main) = two_entries();
    assert_eq!(startup.pending(), Some(&name("audit")));

    audit.send_replace(Phase::Started);
    assert_eq!(startup.pending(), Some(&name("main")));

    main.send_replace(Phase::Started);
    assert_eq!(startup.pending(), None);

    assert_eq!(Startup::empty().pending(), None);
}

#[tokio::test]
async fn the_wait_ends_with_the_last_backend_that_starts() {
    for audit_is_last in [false, true] {
        let (startup, audit, main) = two_entries();
        let (first, last) = if audit_is_last {
            (main, audit)
        } else {
            (audit, main)
        };
        let mut completed = std::pin::pin!(startup.completed());
        let mut unwoken = Context::from_waker(Waker::noop());
        assert!(
            completed.as_mut().poll(&mut unwoken).is_pending(),
            "neither has started"
        );

        first.send_replace(Phase::Started);
        assert!(
            completed.as_mut().poll(&mut unwoken).is_pending(),
            "one of two has started"
        );

        // `join!` polls the wait before the start, so the start has to wake it.
        let (ended, _) = tokio::join!(biased; tokio::time::timeout(BOUND, completed), async {
            last.send_replace(Phase::Started)
        });
        ended
            .expect("the wait ends once both have started")
            .expect("both signals reached their start");
    }
}

#[tokio::test]
async fn a_startup_signal_that_closes_is_an_error() {
    let (startup, audit, main) = two_entries();
    audit.send_replace(Phase::Started);
    // A signal that closes after the start is no fault: `Started` stays.
    drop(audit);
    drop(main);

    let error = tokio::time::timeout(BOUND, startup.completed())
        .await
        .expect("a closed signal ends the wait")
        .expect_err("`main` never started");

    assert_eq!(
        error.to_string(),
        "storage backend 'main' dropped its startup signal before it started"
    );
}

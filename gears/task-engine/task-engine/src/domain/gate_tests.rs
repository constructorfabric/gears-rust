use uuid::Uuid;

use super::*;

fn config(permits: u32) -> AdmissionConfig {
    AdmissionConfig {
        max_inflight_requests: permits,
        acquire_timeout_ms: 20,
        ..AdmissionConfig::default()
    }
}

#[tokio::test]
async fn a_full_gate_refuses_after_a_short_wait() {
    let gate = Gate::new(&config(1));
    let held = gate.enter().await.expect("a permit");
    assert_eq!(gate.free(), 0);
    assert!(matches!(
        gate.enter().await,
        Err(DomainError::Overloaded { .. })
    ));
    drop(held);
    assert!(gate.enter().await.is_ok());
}

#[test]
fn one_caller_holds_no_more_than_its_share() {
    let shares = Shares::new(2);
    let (greedy, other) = (Uuid::new_v4(), Uuid::new_v4());
    let first = shares.take(greedy).expect("a place");
    let _second = shares.take(greedy).expect("a place");
    // The share of the caller is used up; another caller is not touched.
    assert!(shares.take(greedy).is_none());
    assert!(shares.take(other).is_some());
    // A place that is given back can be taken again.
    drop(first);
    assert_eq!(shares.held_by(greedy), 1);
    assert!(shares.take(greedy).is_some());
    // A caller that holds nothing is forgotten.
    assert_eq!(shares.held_by(other), 0);
}

#[test]
fn a_cap_of_zero_is_no_cap() {
    let shares = Shares::new(0);
    let caller = Uuid::new_v4();
    let places: Vec<_> = (0..100).map(|_| shares.take(caller)).collect();
    assert!(places.iter().all(Option::is_some));
}

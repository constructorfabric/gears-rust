//! Executable model of the acceptance and closure rules in toolkit-oop ADR-0011.
//! Time is an explicit millisecond count and storage applies one mutation at a time.

const TTL: i64 = 30_000;
const GRACE: i64 = 30_000;
const CLOCK_MARGIN: i64 = 1_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Visibility {
    Serving,
    Quarantined,
    Hidden,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Attempt {
    generation: u64,
    id: u64,
    sent_at: i64,
    version: u64,
}

#[derive(Clone, Copy, Debug)]
struct Timely(Attempt);

#[derive(Clone, Copy, Debug)]
struct Lease {
    generation: u64,
    version: u64,
    expires_at: i64,
    published: Option<u64>,
    prepared: Option<Attempt>,
    closed: bool,
}

impl Lease {
    fn new(generation: u64, now: i64) -> Self {
        Self {
            generation,
            version: 1,
            expires_at: now + TTL,
            published: None,
            prepared: None,
            closed: false,
        }
    }

    fn visibility(self, now: i64, clock_trusted: bool) -> Visibility {
        if !clock_trusted || self.closed || now >= self.expires_at + GRACE {
            Visibility::Hidden
        } else if now >= self.expires_at {
            Visibility::Quarantined
        } else {
            Visibility::Serving
        }
    }

    fn prepare(
        &mut self,
        generation: u64,
        expected_version: u64,
        id: u64,
        sent_at: i64,
    ) -> Option<Attempt> {
        if self.closed || self.generation != generation || self.version != expected_version {
            return None;
        }
        self.version += 1;
        let attempt = Attempt {
            generation,
            id,
            sent_at,
            version: self.version,
        };
        self.prepared = Some(attempt);
        Some(attempt)
    }

    fn confirm(&mut self, Timely(attempt): Timely) -> bool {
        if self.closed
            || self.generation != attempt.generation
            || self.version != attempt.version
            || self.prepared != Some(attempt)
        {
            return false;
        }
        self.version += 1;
        self.expires_at = attempt.sent_at + TTL;
        self.prepared = None;
        self.published = Some(attempt.id);
        true
    }

    fn close(
        &mut self,
        generation: u64,
        expected_version: u64,
        now: i64,
        clock_trusted: bool,
    ) -> bool {
        if !clock_trusted
            || self.closed
            || self.generation != generation
            || self.version != expected_version
            || now - CLOCK_MARGIN < self.expires_at + GRACE
        {
            return false;
        }
        self.version += 1;
        self.prepared = None;
        self.closed = true;
        true
    }
}

fn accept_ack(
    attempt: Attempt,
    cutoff: i64,
    ack: Option<i64>,
    clock_trusted: bool,
) -> Option<Timely> {
    let ack = ack?;
    (clock_trusted && ack + CLOCK_MARGIN < cutoff).then_some(Timely(attempt))
}

#[test]
fn grace_is_quarantine_and_late_prepare_cannot_restore_an_unobserved_lease() {
    let mut lease = Lease::new(42, 0);
    // The writer dispatches at 59s. Storage first sees the request at 61s.
    let attempt = lease.prepare(42, 1, 100, 59_000).unwrap();
    let proof = accept_ack(attempt, 60_000, Some(61_000), true);
    assert!(proof.is_none());
    assert_eq!(lease.expires_at, TTL);
    assert_eq!(lease.visibility(29_999, true), Visibility::Serving);
    assert_eq!(lease.visibility(30_000, true), Visibility::Quarantined);
    assert_eq!(lease.visibility(59_999, true), Visibility::Quarantined);
    assert_eq!(lease.visibility(60_000, true), Visibility::Hidden);
    assert_eq!(lease.visibility(61_000, true), Visibility::Hidden);
}

#[test]
fn cutoff_uses_a_strict_margin_in_both_clock_directions() {
    let mut lease = Lease::new(42, 0);
    let attempt = lease.prepare(42, 1, 100, 57_000).unwrap();
    for skew in [-CLOCK_MARGIN, CLOCK_MARGIN] {
        assert!(accept_ack(attempt, 60_000, Some(60_000 + skew), true).is_none());
        assert!(accept_ack(attempt, 60_000, Some(61_000 + skew), true).is_none());
        assert!(accept_ack(attempt, 60_000, Some(57_000 + skew), true).is_some());
    }
    assert!(accept_ack(attempt, 60_000, Some(59_000), true).is_none());
    assert!(accept_ack(attempt, 60_000, Some(58_999), true).is_some());
    assert!(accept_ack(attempt, 60_000, Some(58_000), false).is_none());
    assert!(!lease.close(42, attempt.version, 60_999, true));
    assert!(lease.close(42, attempt.version, 61_000, true));
}

#[test]
fn reply_loss_and_restart_have_only_published_evidence() {
    let mut lease = Lease::new(42, 0);
    let attempt = lease.prepare(42, 1, 100, 57_000).unwrap();
    assert!(accept_ack(attempt, 60_000, None, true).is_none());
    let restarted = lease;
    assert_eq!(restarted.prepared, Some(attempt));
    assert_eq!(restarted.published, None);
    assert_eq!(restarted.visibility(61_000, true), Visibility::Hidden);

    let proof = accept_ack(attempt, 60_000, Some(58_000), true).unwrap();
    // Discard the confirm response and reconstruct the reader from storage.
    let _ = lease.confirm(proof);
    let restarted = lease;
    assert_eq!(restarted.published, Some(attempt.id));
    assert_eq!(restarted.visibility(61_000, true), Visibility::Serving);
    assert_eq!(restarted.visibility(117_000, true), Visibility::Hidden);
}

#[test]
fn timely_confirm_without_a_closer_uses_the_attempt_time() {
    let mut lease = Lease::new(42, 0);
    let attempt = lease.prepare(42, 1, 100, 57_000).unwrap();
    let proof = accept_ack(attempt, 60_000, Some(58_000), true).unwrap();
    assert_eq!(lease.visibility(61_000, true), Visibility::Hidden);
    assert!(lease.confirm(proof));
    assert_eq!(lease.visibility(61_000, true), Visibility::Serving);
    assert_eq!(lease.visibility(87_000, true), Visibility::Quarantined);
    assert_eq!(lease.visibility(117_000, true), Visibility::Hidden);
}

#[test]
fn all_completion_orders_fence_closure_and_competing_renewals() {
    for first_to_prepare in [100, 101] {
        // Both replicas read the same initial version. The first prepare wins.
        let second_to_prepare = if first_to_prepare == 100 { 101 } else { 100 };
        let mut lease = Lease::new(42, 0);
        let first = lease.prepare(42, 1, first_to_prepare, 56_000).unwrap();
        assert!(lease.prepare(42, 1, second_to_prepare, 57_000).is_none());
        let second = lease
            .prepare(42, first.version, second_to_prepare, 57_000)
            .unwrap();
        let proofs = [
            accept_ack(first, 60_000, Some(58_000), true).unwrap(),
            accept_ack(second, 60_000, Some(58_001), true).unwrap(),
        ];

        // Complete the two confirms and the closer in all six orders.
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut stored = lease;
            let mut committed = [false; 3];
            for operation in order {
                committed[operation] = if operation == 2 {
                    stored.close(42, second.version, 61_000, true)
                } else {
                    stored.confirm(proofs[operation])
                };
            }
            assert!(!committed[0], "superseded prepare in {order:?}");
            assert_ne!(
                committed[1], committed[2],
                "confirm versus close in {order:?}"
            );
            if committed[2] {
                assert_eq!(stored.visibility(61_000, true), Visibility::Hidden);
                assert!(!stored.confirm(proofs[1]));
                let mut successor = Lease::new(43, 61_000);
                assert!(!successor.confirm(proofs[1]));
                assert!(!successor.close(42, 1, 100_000, true));
            } else {
                assert_eq!(stored.visibility(61_000, true), Visibility::Serving);
                assert_eq!(stored.published, Some(second_to_prepare));
                assert!(!stored.close(42, stored.version, 61_000, true));
            }
        }
    }
}

#[test]
fn closer_revalidates_its_version_when_prepare_wins_the_first_cas() {
    let initial = Lease::new(42, 0);
    let mut close_first = initial;
    assert!(close_first.close(42, initial.version, 61_000, true));
    assert!(
        close_first
            .prepare(42, initial.version, 100, 59_000)
            .is_none()
    );

    let mut prepare_first = initial;
    let attempt = prepare_first
        .prepare(42, initial.version, 100, 59_000)
        .unwrap();
    assert!(accept_ack(attempt, 60_000, Some(61_000), true).is_none());
    assert!(!prepare_first.close(42, initial.version, 61_000, true));
    assert_eq!(prepare_first.visibility(61_000, true), Visibility::Hidden);
    assert!(prepare_first.close(42, attempt.version, 61_000, true));
}

#[test]
fn loss_of_clock_trust_hides_routes_and_fences_durable_closure() {
    let original = Lease::new(42, 0);
    for observed_time in [29_000, 61_000] {
        let mut lease = original;
        assert_eq!(lease.visibility(observed_time, false), Visibility::Hidden);
        assert!(!lease.close(42, original.version, observed_time, false));
        assert_eq!(lease.version, original.version);
        assert_eq!(lease.expires_at, original.expires_at);
        assert!(!lease.closed);
        assert_eq!(lease.visibility(29_000, true), Visibility::Serving);
        assert!(lease.close(42, original.version, 61_000, true));
    }
}

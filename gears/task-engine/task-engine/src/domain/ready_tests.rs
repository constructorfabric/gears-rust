//! Tests of the ready index.

use std::time::Duration;

use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{Readiness, ReadyIndex};

fn index() -> ReadyIndex {
    ReadyIndex::new(Duration::from_secs(60), 16)
}

#[test]
fn an_answer_is_known_only_after_it_was_noted() {
    let index = index();
    let queue = Uuid::new_v4();
    let scope = AccessScope::for_tenant(Uuid::new_v4());

    assert_eq!(index.look(queue, &scope, 0), None);
    index.note(queue, &scope, Readiness::Empty, 0);
    assert_eq!(index.look(queue, &scope, 0), Some(Readiness::Empty));
}

#[test]
fn a_signal_makes_every_answer_stale() {
    let index = index();
    let queue = Uuid::new_v4();
    let scope = AccessScope::for_tenant(Uuid::new_v4());

    index.note(queue, &scope, Readiness::Empty, 4);
    assert_eq!(index.look(queue, &scope, 5), None);
    // The answer read at the later count is the one that holds.
    index.note(queue, &scope, Readiness::Ready, 5);
    assert_eq!(index.look(queue, &scope, 5), Some(Readiness::Ready));
}

#[test]
fn an_answer_gets_too_old() {
    let index = ReadyIndex::new(Duration::ZERO, 16);
    let queue = Uuid::new_v4();
    let scope = AccessScope::for_tenant(Uuid::new_v4());

    index.note(queue, &scope, Readiness::Ready, 0);
    assert_eq!(index.look(queue, &scope, 0), None);
}

#[test]
fn scopes_and_queues_do_not_share_an_answer() {
    let index = index();
    let queue = Uuid::new_v4();
    let one = AccessScope::for_tenant(Uuid::new_v4());
    let other = AccessScope::for_tenant(Uuid::new_v4());

    index.note(queue, &one, Readiness::Ready, 0);

    assert_eq!(index.look(queue, &other, 0), None);
    assert_eq!(index.look(Uuid::new_v4(), &one, 0), None);
    assert_eq!(index.look(queue, &one, 0), Some(Readiness::Ready));
}

#[test]
fn equal_scopes_share_an_answer() {
    let index = index();
    let queue = Uuid::new_v4();
    let tenant = Uuid::new_v4();

    index.note(
        queue,
        &AccessScope::for_tenant(tenant),
        Readiness::Blocked,
        0,
    );

    assert_eq!(
        index.look(queue, &AccessScope::for_tenant(tenant), 0),
        Some(Readiness::Blocked)
    );
    assert_eq!(index.len(), 1);
}

#[test]
fn a_full_index_drops_old_entries_and_stays_bounded() {
    let index = ReadyIndex::new(Duration::from_secs(60), 16);
    let scope = AccessScope::for_tenant(Uuid::new_v4());
    for _ in 0..200 {
        index.note(Uuid::new_v4(), &scope, Readiness::Empty, 0);
    }
    assert!(index.len() <= 16, "{} entries", index.len());
    assert!(!index.is_empty());
}

#[tokio::test]
async fn the_gate_of_an_entry_lets_one_reader_in() {
    let index = index();
    let queue = Uuid::new_v4();
    let scope = AccessScope::for_tenant(Uuid::new_v4());

    let gate = index.gate(queue, &scope);
    let held = gate.lock().await;
    assert!(index.gate(queue, &scope).try_lock().is_err());
    drop(held);
    assert!(index.gate(queue, &scope).try_lock().is_ok());
}

#[test]
fn each_scope_has_its_own_turn_in_a_queue() {
    let index = index();
    let (queue, other_queue) = (Uuid::new_v4(), Uuid::new_v4());
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let many = AccessScope::for_tenants(vec![first, second]);
    let one = AccessScope::for_tenant(second);

    assert_eq!(index.served(queue, &many), None);
    index.serve(queue, &many, first);
    // A worker that sees one tenant served that tenant, again and again.
    index.serve(queue, &one, second);
    index.serve(queue, &one, second);
    assert_eq!(index.served(queue, &many), Some(first));
    assert_eq!(index.served(queue, &one), Some(second));
    assert_eq!(index.served(other_queue, &many), None);
    // An equal scope built anew goes on where the first one was.
    let again = AccessScope::for_tenants(vec![first, second]);
    assert_eq!(index.served(queue, &again), Some(first));
}

#[test]
fn the_turn_and_the_answer_of_a_scope_do_not_change_each_other() {
    let index = index();
    let queue = Uuid::new_v4();
    let tenant = Uuid::new_v4();
    let scope = AccessScope::for_tenant(tenant);

    // A turn alone says nothing about whether the queue has work.
    index.serve(queue, &scope, tenant);
    assert_eq!(index.look(queue, &scope, 0), None);
    index.note(queue, &scope, Readiness::Empty, 0);
    assert_eq!(index.served(queue, &scope), Some(tenant));
    // A newer answer, or one that went stale, keeps the turn.
    index.note(queue, &scope, Readiness::Ready, 1);
    assert_eq!(index.look(queue, &scope, 2), None);
    assert_eq!(index.served(queue, &scope), Some(tenant));
}

#[test]
fn turns_stay_inside_the_bound_of_the_index() {
    let index = index();
    let queue = Uuid::new_v4();
    for _ in 0..100 {
        let tenant = Uuid::new_v4();
        index.serve(queue, &AccessScope::for_tenant(tenant), tenant);
    }
    assert!(index.len() <= 16, "{} entries", index.len());
}

#[test]
fn an_answer_tells_how_long_it_is_still_good() {
    let fresh = Duration::from_secs(60);
    let index = ReadyIndex::new(fresh, 16);
    let queue = Uuid::new_v4();
    let scope = AccessScope::for_tenant(Uuid::new_v4());

    assert_eq!(index.looked(queue, &scope, 0), None, "nothing is known");
    index.note(queue, &scope, Readiness::Empty, 0);
    std::thread::sleep(Duration::from_millis(30));
    let (answer, left) = index.looked(queue, &scope, 0).expect("known");
    assert_eq!(answer, Readiness::Empty);
    assert!(left + Duration::from_millis(30) <= fresh, "{left:?}");
    // A signal came after it was read: it is good for nothing.
    assert_eq!(index.looked(queue, &scope, 1), None);
    // Another scope and another queue know nothing of it.
    let other = AccessScope::for_tenant(Uuid::new_v4());
    assert_eq!(index.looked(queue, &other, 0), None);
    assert_eq!(index.looked(Uuid::new_v4(), &scope, 0), None);

    // An answer that ran out is no answer.
    let short = ReadyIndex::new(Duration::from_millis(20), 16);
    short.note(queue, &scope, Readiness::Ready, 0);
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(short.looked(queue, &scope, 0), None, "too old");
}

#[test]
fn the_answer_for_a_whole_queue_is_kept_apart_from_the_answers_of_scopes() {
    let fresh = Duration::from_secs(60);
    let index = ReadyIndex::new(fresh, 16);
    let (queue, other) = (Uuid::new_v4(), Uuid::new_v4());
    let everyone = AccessScope::allow_all();

    assert_eq!(index.queue_has_work(queue, 0), None);
    index.note_queue(queue, false, 0);
    std::thread::sleep(Duration::from_millis(30));
    let (has_work, left) = index.queue_looked(queue, 0).expect("known");
    assert!(!has_work);
    assert!(left + Duration::from_millis(30) <= fresh, "{left:?}");
    assert_eq!(index.queue_has_work(other, 0), None);
    // No scope reads it as its own answer, also not the scope that sees
    // every tenant; and the answer of that scope does not change it.
    assert_eq!(index.look(queue, &everyone, 0), None);
    index.note(queue, &everyone, Readiness::Ready, 0);
    assert_eq!(index.queue_has_work(queue, 0), Some(false));

    // A signal makes it stale like any other answer, and so does time.
    assert_eq!(index.queue_has_work(queue, 1), None);
    index.note_queue(queue, true, 1);
    assert_eq!(index.queue_has_work(queue, 1), Some(true));
    let short = ReadyIndex::new(Duration::from_millis(20), 16);
    short.note_queue(queue, true, 0);
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(short.queue_has_work(queue, 0), None, "too old");
}

#[test]
fn the_answers_for_whole_queues_stay_inside_the_bound_of_the_index() {
    let index = ReadyIndex::new(Duration::from_secs(60), 16);
    for _ in 0..200 {
        index.note_queue(Uuid::new_v4(), false, 0);
    }
    let kept = index
        .queues
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len();
    assert!(kept <= 16, "{kept} queues kept");
}

#[tokio::test]
async fn the_gate_of_a_whole_queue_lets_one_reader_in() {
    let index = index();
    let queue = Uuid::new_v4();
    let gate = index.queue_gate(queue);
    let held = gate.lock().await;
    assert!(index.queue_gate(queue).try_lock().is_err());
    assert!(index.queue_gate(Uuid::new_v4()).try_lock().is_ok());
    drop(held);
    assert!(index.queue_gate(queue).try_lock().is_ok());
}

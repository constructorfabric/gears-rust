use std::collections::BTreeMap;

use crate::membership_reader::Scenario;
use crate::membership_reader::report::{Comparison, Run, growth, succeeded, verdict};
use crate::membership_reader::stats::{Percentiles, Verdict};

fn latency(p95: f64) -> Percentiles {
    Percentiles {
        p50: p95 / 2.0,
        p95,
        p99: p95,
        max: p95,
    }
}

fn run(links: u64, repetition: usize, p95: f64) -> Run {
    Run {
        links,
        scenario: Scenario::Reads,
        repetition,
        calls: 100,
        errors: 0,
        first_error: None,
        answered_per_second: 100.0,
        latency: latency(p95),
        by_size: BTreeMap::new(),
        connection_wait: latency(0.1),
        start_delay: latency(0.1),
        statements_per_call: 1.0,
        hits_per_call: 5.0,
        reads_per_call: 0.0,
        server_ms: 0.1,
        cpus: 0.5,
        host_load: String::new(),
    }
}

/// Six repetitions with these p95 at 1,000 links. At 100 links each one is 1.
fn runs(larger: [f64; 6]) -> Vec<Run> {
    let runs = larger.into_iter().zip(1..);
    let both = runs.flat_map(|(p95, number)| [run(100, number, 1.0), run(1_000, number, p95)]);
    both.collect()
}

/// The verdict, and whether the program ends with success.
fn result(growth: &[Comparison], runs: &[Run]) -> (Option<Verdict>, bool) {
    let verdict = verdict(growth, runs);
    (verdict, succeeded(verdict))
}

#[test]
fn only_a_growth_within_the_threshold_is_a_success() {
    for (larger, expected) in [
        ([1.02, 1.05, 1.01, 1.0, 1.02, 1.03], Verdict::Within),
        ([1.5, 1.4, 1.6, 1.5, 1.5, 1.5], Verdict::Above),
        ([1.0, 1.3, 1.05, 1.0, 1.0, 1.0], Verdict::Undecided),
    ] {
        let runs = runs(larger);
        let result = result(&growth(&[100, 1_000], &runs), &runs);
        assert_eq!(result, (Some(expected), expected == Verdict::Within));
    }
}

/// Nobody knows how long the answer would have taken.
#[test]
fn an_error_is_no_proof() {
    let mut runs = runs([1.0; 6]);
    runs[1].errors = 1;
    let result = result(&growth(&[100, 1_000], &runs), &runs);
    assert_eq!(result, (Some(Verdict::Undecided), false));
}

#[test]
fn a_larger_profile_without_a_growth_is_undecided() {
    let runs = vec![run(100, 1, 1.0), run(1_000, 2, 1.0)];
    let growth = growth(&[100, 1_000], &runs);
    assert!(growth[0].p95.is_none());
    assert_eq!(result(&growth, &runs), (Some(Verdict::Undecided), false));
}

#[test]
fn the_baseline_alone_is_a_success_without_a_verdict() {
    let runs = vec![run(100, 1, 1.0)];
    assert_eq!(result(&growth(&[100], &runs), &runs), (None, true));
}

/// Nearly all of the latency can be the way to the server.
#[test]
fn a_growth_in_the_server_is_shown_and_has_no_threshold() {
    let mut runs = runs([1.0; 6]);
    for run in runs.iter_mut().filter(|run| run.links == 1_000) {
        run.server_ms *= 3.0;
    }
    let growth = growth(&[100, 1_000], &runs);
    assert!((growth[0].server_ms.unwrap().median - 2.0).abs() < 1e-9);
    assert_eq!(result(&growth, &runs), (Some(Verdict::Within), true));
}

fn with_pages(mut runs: Vec<Run>, hits: f64, reads: f64) -> Vec<Run> {
    for run in runs.iter_mut().filter(|run| run.links == 1_000) {
        (run.hits_per_call, run.reads_per_call) = (hits, reads);
    }
    runs
}

/// The baseline needs 5 pages. The p95 has a verdict of its own from six
/// repetitions on, and one repetition alone is enough for the pages.
#[test]
fn more_than_twice_the_pages_are_a_growth_whatever_the_p95_says() {
    let one = || vec![run(100, 1, 1.0), run(1_000, 1, 1.0)];
    for (runs, hits, reads, expected) in [
        (runs([1.0; 6]), 6.0, 0.0, Verdict::Within),
        (runs([1.0; 6]), 10.0, 0.0, Verdict::Within),
        (runs([1.0; 6]), 10.5, 0.0, Verdict::Above),
        // It does not matter where the pages come from.
        (runs([1.0; 6]), 5.0, 5.5, Verdict::Above),
        (one(), 6.0, 0.0, Verdict::Undecided),
        (one(), 744.0, 0.0, Verdict::Above),
    ] {
        let runs = with_pages(runs, hits, reads);
        let result = result(&growth(&[100, 1_000], &runs), &runs);
        let succeeds = expected == Verdict::Within;
        assert_eq!(result, (Some(expected), succeeds), "{hits} and {reads}");
    }
}

/// The pages speak only against a profile.
#[test]
fn few_pages_do_not_make_a_slow_read_good() {
    let runs = with_pages(runs([1.5; 6]), 1.0, 0.0);
    let growth = growth(&[100, 1_000], &runs);
    assert_eq!(growth[0].pages, Some(0.2));
    assert_eq!(result(&growth, &runs), (Some(Verdict::Above), false));
}

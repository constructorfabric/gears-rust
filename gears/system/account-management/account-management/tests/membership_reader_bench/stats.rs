use crate::membership_reader::stats::{
    Growth, Percentiles, Spread, Verdict, outside_of_the_interval, percentile,
};

fn numbers(range: std::ops::RangeInclusive<u32>) -> Vec<f64> {
    range.map(f64::from).collect()
}

#[track_caller]
fn assert_close(left: f64, right: f64) {
    assert!((left - right).abs() < 1e-9, "{left} is not {right}");
}

#[test]
fn a_percentile_is_the_nearest_rank() {
    let hundred = numbers(1..=100);
    for (percent, expected) in [(1, 1.0), (50, 50.0), (95, 95.0), (99, 99.0), (100, 100.0)] {
        assert_eq!(percentile(&hundred, percent), Some(expected), "{percent}");
    }
    // 95 % of 10 samples are 9.5 of them, so the tenth is needed.
    let ten = numbers(1..=10);
    assert_eq!(percentile(&ten, 95), Some(10.0));
    assert_eq!(percentile(&ten, 50), Some(5.0));
    assert_eq!(percentile(&[7.0], 1), Some(7.0));
    assert_eq!(percentile(&[], 50), None);
}

#[test]
fn percentiles_do_not_depend_on_the_order_of_the_samples() {
    let mut samples = numbers(1..=200);
    samples.reverse();
    let percentiles = Percentiles::of(samples).unwrap();
    let expected = Percentiles {
        p50: 100.0,
        p95: 190.0,
        p99: 198.0,
        max: 200.0,
    };
    assert_eq!(percentiles, expected);
    assert_eq!(Percentiles::of(Vec::new()), None);
}

/// One slow answer in twenty is in the p95 as soon as there is a second one.
#[test]
fn rare_slow_answers_reach_the_higher_percentiles() {
    let with_slow = |slow: usize| {
        let mut samples = vec![1.0; 100 - slow];
        samples.extend(vec![50.0; slow]);
        Percentiles::of(samples).unwrap()
    };
    assert_close(with_slow(5).p95, 1.0);
    assert_close(with_slow(6).p95, 50.0);
    assert_close(with_slow(1).p99, 1.0);
    assert_close(with_slow(1).max, 50.0);
}

#[test]
fn a_spread_has_the_median_and_both_ends() {
    let spread = Spread::of(vec![3.0, 1.0, 2.0]).unwrap();
    assert_eq!(
        (spread.lowest, spread.median, spread.highest),
        (1.0, 2.0, 3.0)
    );
    assert_close(Spread::of(vec![1.0, 2.0, 4.0, 9.0]).unwrap().median, 3.0);
    assert_eq!(Spread::of(Vec::new()), None);
}

/// From the table of the sign test.
#[test]
fn more_repetitions_narrow_the_interval() {
    for (n, outside) in [
        (1, 0),
        (3, 0),
        (5, 0),
        (6, 0),
        (8, 0),
        (9, 1),
        (11, 1),
        (12, 2),
        (20, 5),
        (1_000, 468),
    ] {
        assert_eq!(outside_of_the_interval(n), outside, "{n} repetitions");
    }
}

/// The growth of a value that is 1 in the smaller profile. Each repetition counts
/// twice, because three decide nothing.
fn growth(larger: &[f64]) -> Growth {
    let pairs: Vec<_> = larger.iter().map(|larger| (1.0, *larger)).collect();
    Growth::of(&pairs.repeat(2)).unwrap()
}

/// All values of five are on one side of the true median in 1 of 16 cases.
#[test]
fn fewer_than_six_repetitions_decide_nothing() {
    for (repetitions, verdict) in [
        (5, Verdict::Undecided),
        (6, Verdict::Within),
        (1_000, Verdict::Within),
    ] {
        let growth = Growth::of(&vec![(1.0, 1.0); repetitions]).unwrap();
        assert_eq!(growth.verdict, verdict, "{repetitions} repetitions");
    }
}

#[test]
fn only_a_growth_that_every_repetition_shows_is_decided() {
    for (larger, verdict) in [
        (vec![1.01, 0.98, 1.09], Verdict::Within),
        (vec![0.5, 0.6, 0.7], Verdict::Within),
        (vec![1.2, 1.11, 5.0], Verdict::Above),
        // The median alone would say yes or no.
        (vec![1.01, 0.98, 1.3], Verdict::Undecided),
        (vec![1.2, 1.3, 1.05], Verdict::Undecided),
    ] {
        assert_eq!(growth(&larger).verdict, verdict, "{larger:?}");
    }
}

/// One disturbed repetition among many does not hide the result, and it is still
/// shown.
#[test]
fn an_outlier_among_many_repetitions_is_shown_and_does_not_decide() {
    let mut larger = vec![1.02; 11];
    larger.push(3.0);
    let growth = growth(&larger);
    assert_eq!(growth.verdict, Verdict::Within);
    assert_close(growth.to, 0.02);
    assert_close(growth.highest, 2.0);
}

/// The machine got slower during the run. The repetitions differ, and the
/// growth is the same in each.
#[test]
fn a_machine_that_slows_down_does_not_look_like_growth() {
    let growth = Growth::of(&[(1.0, 1.05), (2.0, 2.1), (4.0, 4.2)].repeat(2)).unwrap();
    assert_close(growth.lowest, 0.05);
    assert_close(growth.highest, 0.05);
    assert_eq!(growth.verdict, Verdict::Within);
}

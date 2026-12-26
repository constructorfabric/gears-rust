//! Percentiles, and what can be said about the growth between two profiles.

use serde::Serialize;

/// The growth of the p95 that the requirement allows.
pub const THRESHOLD: f64 = 0.10;
/// How many times the pages of the baseline a read may need. The index has one
/// level more for a much larger table, which is far below this. A read that has
/// lost its index is far above it.
pub const MOST_PAGES: f64 = 2.0;
/// All values of five repetitions are on one side of the true median in one of 16
/// cases, so fewer than six cannot reach a confidence of 95 %.
const FEWEST_REPETITIONS: usize = 6;
/// Soon above that `0.5^n` is zero as a number, and [`outside_of_the_interval`]
/// finds no end.
pub const MOST_REPETITIONS: u64 = 1_000;

/// Milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Percentiles {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl Percentiles {
    /// `None` without a sample.
    pub fn of(mut samples: Vec<f64>) -> Option<Self> {
        samples.sort_by(f64::total_cmp);
        Some(Self {
            p50: percentile(&samples, 50)?,
            p95: percentile(&samples, 95)?,
            p99: percentile(&samples, 99)?,
            max: *samples.last()?,
        })
    }
}

/// The smallest sample that at least `percent` of all samples do not exceed
/// (nearest rank). It is always a sample that was measured, and never lower than
/// an interpolated value would be.
pub fn percentile(sorted: &[f64], percent: usize) -> Option<f64> {
    let rank = (sorted.len() * percent).div_ceil(100);
    sorted.get(rank.max(1) - 1).copied()
}

/// One value from each repetition, in short.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Spread {
    pub median: f64,
    pub lowest: f64,
    pub highest: f64,
}

impl Spread {
    /// `None` without a value.
    pub fn of(mut values: Vec<f64>) -> Option<Self> {
        values.sort_by(f64::total_cmp);
        Some(Self {
            median: median(&values)?,
            lowest: *values.first()?,
            highest: *values.last()?,
        })
    }
}

/// The value in the middle, or half way between the two there.
fn median(sorted: &[f64]) -> Option<f64> {
    let upper = sorted.get(sorted.len().div_euclid(2))?;
    let lower = sorted.get(sorted.len().checked_sub(1)?.div_euclid(2))?;
    Some(f64::midpoint(*lower, *upper))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The growth is at most [`THRESHOLD`].
    Within,
    /// It is more.
    Above,
    /// The repetitions differ too much to tell.
    Undecided,
}

/// The growth of a value from one profile to another, `0.1` for 10 %.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Growth {
    pub median: f64,
    pub lowest: f64,
    pub highest: f64,
    /// The true median of the growth is between these two with a confidence of
    /// 95 %, if there are at least six repetitions.
    pub from: f64,
    pub to: f64,
    pub verdict: Verdict,
}

impl Growth {
    /// Each pair is the value of the smaller and of the larger profile from one
    /// repetition. Both were measured one after the other, so whatever slows the
    /// machine down for longer than that changes both and not their ratio.
    pub fn of(pairs: &[(f64, f64)]) -> Option<Self> {
        let mut growths: Vec<_> = pairs.iter().map(|(from, to)| to / from - 1.0).collect();
        growths.sort_by(f64::total_cmp);
        let outside = outside_of_the_interval(growths.len());
        let from = *growths.get(outside)?;
        let to = *growths.get(growths.len() - 1 - outside)?;
        let verdict = if growths.len() < FEWEST_REPETITIONS {
            Verdict::Undecided
        } else if to <= THRESHOLD {
            Verdict::Within
        } else if from > THRESHOLD {
            Verdict::Above
        } else {
            Verdict::Undecided
        };
        Some(Self {
            median: median(&growths)?,
            lowest: *growths.first()?,
            highest: *growths.last()?,
            from,
            to,
            verdict,
        })
    }
}

/// How many of the lowest and of the highest of `n` sorted values can be left
/// out, so that the rest still holds the true median in 95 % of all cases. It
/// assumes nothing about the distribution: each value is below the true median
/// with a probability of one half, so the number of values below it follows from
/// throwing a coin `n` times.
pub fn outside_of_the_interval(n: usize) -> usize {
    // The probability of exactly `k` values below the median, for k = 0, 1, ...
    let mut exactly = 0.5_f64.powi(i32::try_from(n).unwrap_or(i32::MAX));
    let mut up_to = exactly;
    let mut k = 0_u32;
    let mut outside = 0;
    while 2.0 * up_to <= 0.05 {
        outside = k as usize;
        k += 1;
        exactly *= f64::from(u32::try_from(n).unwrap_or(u32::MAX) + 1 - k) / f64::from(k);
        up_to += exactly;
    }
    outside
}

//! What the caller asks for, in environment variables.

use std::time::Duration;

use anyhow::{Context, Result, ensure};

use super::stats::MOST_REPETITIONS;

/// The links in the baseline, to which every larger number is compared.
pub const BASELINE: u64 = 300_000;

pub struct Settings {
    /// The number of unrelated links in each profile, the baseline first.
    pub links: Vec<u64>,
    /// Of the reads alone. The other scenarios are measured at most 8 times.
    ///
    /// Many short measurements say more than a few long ones: something that
    /// disturbs the machine now and then is in some of them and not in all.
    pub repetitions: usize,
    /// The reads that start in one second, whether or not earlier ones have
    /// ended.
    pub rate: u32,
    /// How long one measurement takes.
    pub window: Duration,
}

impl Settings {
    /// `variable` gives the value of an environment variable.
    pub fn from_variables(variable: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let number = |name: &str, default: u64| -> Result<u64> {
            let Some(value) = variable(name) else {
                return Ok(default);
            };
            let value = value.replace('_', "");
            value
                .parse()
                .with_context(|| format!("{name} is no number: {value}"))
        };
        let mut links = vec![BASELINE];
        for larger in variable("BENCH_LINKS").iter().flat_map(|v| v.split(',')) {
            let larger = larger.trim().replace('_', "");
            let larger = larger
                .parse()
                .with_context(|| format!("BENCH_LINKS is no list of numbers: {larger}"))?;
            if !links.contains(&larger) {
                links.push(larger);
            }
        }
        let repetitions = number("BENCH_REPETITIONS", 8)?;
        ensure!(
            (3..=MOST_REPETITIONS).contains(&repetitions),
            "BENCH_REPETITIONS must be 3 to {MOST_REPETITIONS}: one run does not show its own \
             noise, and more cannot be judged"
        );
        Ok(Self {
            links,
            repetitions: usize::try_from(repetitions)?,
            rate: u32::try_from(number("BENCH_RATE", 500)?)?,
            window: Duration::from_secs(number("BENCH_SECONDS", 1)?),
        })
    }
}

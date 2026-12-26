//! The result, as text and as JSON.

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;
use serde_json::Value;
use sysinfo::System;

use super::Scenario;
use super::seed::Size;
use super::server::Facts;
use super::stats::{Growth, MOST_PAGES, Percentiles, Spread, Verdict};

/// Every latency is in milliseconds, from the planned start of a read.
#[derive(Debug, Serialize)]
pub struct Report {
    pub host: Host,
    pub server: Facts,
    /// The connections of the pool that the reader shares.
    pub pool: u32,
    /// The reads per second.
    pub rate: u32,
    pub window_seconds: f64,
    /// Of the reads alone.
    pub repetitions: usize,
    pub test_users: usize,
    /// The baseline first.
    pub profiles: Vec<Profile>,
    /// The growth of the p95 that is allowed, `0.1` for 10 %.
    pub threshold: f64,
    /// How many times the pages of the baseline are allowed for a read.
    pub most_pages: f64,
    /// `None` when only the baseline was measured.
    pub verdict: Option<Verdict>,
    pub growth: Vec<Comparison>,
    pub runs: Vec<Run>,
}

/// The machine that offers the load.
#[derive(Debug, Serialize)]
pub struct Host {
    pub system: String,
    pub cpu: String,
    pub cpus: usize,
    pub memory_gib: u64,
    pub load: String,
}

#[derive(Debug, Serialize)]
pub struct Profile {
    /// Without the links of the test users.
    pub links: u64,
    pub size: Size,
    pub seconds_to_load: f64,
}

/// One measurement.
#[derive(Debug, Serialize)]
pub struct Run {
    pub links: u64,
    pub scenario: Scenario,
    pub repetition: usize,
    pub calls: usize,
    pub errors: usize,
    /// Why the first of them had no answer.
    pub first_error: Option<String>,
    pub answered_per_second: f64,
    pub latency: Percentiles,
    /// The latency for the users with each number of groups.
    pub by_size: BTreeMap<usize, Percentiles>,
    /// Until the statement has a connection. A part of the latency.
    pub connection_wait: Percentiles,
    /// How late this program has started the reads. A part of the latency.
    pub start_delay: Percentiles,
    pub statements_per_call: f64,
    /// Pages that were in the shared buffers, and pages that were not.
    pub hits_per_call: f64,
    pub reads_per_call: f64,
    /// The mean time in the server, without the network and the client.
    pub server_ms: f64,
    /// The CPUs that the container has used, 1.0 for a whole one.
    pub cpus: f64,
    /// The load of the host in the last 1, 5 and 15 minutes.
    pub host_load: String,
}

/// The growth of the reads alone against the baseline.
#[derive(Debug, Serialize)]
pub struct Comparison {
    pub links: u64,
    /// The threshold is about this one. `None` if it could not be computed.
    pub p95: Option<Growth>,
    /// Of [`Run::server_ms`]. Most of a latency is the way to the server and back,
    /// and that part never grows. This one shows a growth that it could hide.
    pub server_ms: Option<Growth>,
    /// How many times the pages of the baseline one read needs. The median of the
    /// repetitions, which hardly differ: the machine has no influence on it.
    pub pages: Option<f64>,
}

impl Run {
    fn pages_per_call(&self) -> f64 {
        self.hits_per_call + self.reads_per_call
    }
}

impl Host {
    pub fn now() -> Self {
        let mut system = System::new();
        system.refresh_cpu_all();
        system.refresh_memory();
        let name = System::long_os_version().unwrap_or_default();
        Self {
            system: format!("{name} {}", System::cpu_arch()),
            cpu: system
                .cpus()
                .first()
                .map_or("", |cpu| cpu.brand())
                .to_owned(),
            cpus: system.cpus().len(),
            memory_gib: system.total_memory() >> 30,
            load: Self::load(),
        }
    }

    pub fn load() -> String {
        let load = System::load_average();
        format!("{:.2} {:.2} {:.2}", load.one, load.five, load.fifteen)
    }
}

/// Compare the reads of each larger number of links with those of the first one,
/// repetition by repetition.
pub fn growth(links: &[u64], runs: &[Run]) -> Vec<Comparison> {
    let Some((baseline, larger)) = links.split_first() else {
        return Vec::new();
    };
    let reads = |links: u64| {
        let of = move |run: &&Run| run.links == links && run.scenario == Scenario::Reads;
        runs.iter().filter(of)
    };
    let pairs = |links: u64, value: fn(&Run) -> f64| -> Vec<_> {
        let pairs = reads(links).filter_map(|run| {
            let mut before = reads(*baseline);
            let before = before.find(|before| before.repetition == run.repetition)?;
            Some((value(before), value(run)))
        });
        pairs.collect()
    };
    let larger = larger.iter().map(|links| {
        let pages = pairs(*links, Run::pages_per_call);
        let times = pages.iter().map(|(before, now)| now / before).collect();
        Comparison {
            links: *links,
            p95: Growth::of(&pairs(*links, |run| run.latency.p95)),
            server_ms: Growth::of(&pairs(*links, |run| run.server_ms)),
            pages: Spread::of(times).map(|times| times.median),
        }
    });
    larger.collect()
}

/// Whether the p95 of the reads alone grows by no more than the threshold. `None`
/// when only the baseline was measured. An error in one of these reads leaves no
/// answer, because nobody knows how long it would have taken.
///
/// Too many pages for one read are a growth, whatever the p95 says and however
/// few repetitions there are. Few pages prove nothing: a read can also be slow
/// for another reason.
pub fn verdict(growth: &[Comparison], runs: &[Run]) -> Option<Verdict> {
    let mut reads = runs.iter().filter(|run| run.scenario == Scenario::Reads);
    let without_errors = reads.all(|run| run.errors == 0);
    let of = |larger: &Comparison| {
        if larger.pages.is_some_and(|times| times > MOST_PAGES) {
            return Verdict::Above;
        }
        larger.p95.map_or(Verdict::Undecided, |p95| p95.verdict)
    };
    let verdicts: Vec<_> = growth.iter().map(of).collect();
    if verdicts.is_empty() {
        None
    } else if verdicts.contains(&Verdict::Above) {
        Some(Verdict::Above)
    } else if without_errors && verdicts.iter().all(|v| *v == Verdict::Within) {
        Some(Verdict::Within)
    } else {
        Some(Verdict::Undecided)
    }
}

/// Whether the program ends with success. Growth above the threshold and growth
/// that nobody can tell from noise are both no proof.
pub fn succeeded(verdict: Option<Verdict>) -> bool {
    verdict.is_none_or(|verdict| verdict == Verdict::Within)
}

/// A table of what the JSON has. The numbers of all repetitions are one line: the
/// median, the lowest and the highest.
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Ok(Value::Object(mut report)) = serde_json::to_value(self) else {
            return Err(fmt::Error);
        };
        let runs = report.remove("runs");
        let mut measured = BTreeMap::<_, Vec<_>>::new();
        for run in runs
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let scenario = run["scenario"].as_str().unwrap_or_default();
            for (name, value) in leaves(scenario, run) {
                if let Some(value) = value.as_f64() {
                    let name = format!("{name}.{}", run["links"]);
                    measured.entry(name).or_default().push(value);
                }
            }
        }
        for (name, values) in measured {
            let Some(of) = Spread::of(values) else {
                continue;
            };
            writeln!(
                f,
                "{name:<50} {:.3} ({:.3} .. {:.3})",
                of.median, of.lowest, of.highest
            )?;
        }
        for (name, value) in report.iter().flat_map(|(name, part)| leaves(name, part)) {
            writeln!(f, "{name:<50} {value}")?;
        }
        Ok(())
    }
}

/// Every value inside of `value` that has no parts, with the path to it.
fn leaves(path: &str, value: &Value) -> Vec<(String, Value)> {
    let parts: Vec<_> = match value {
        Value::Object(parts) => parts
            .iter()
            .map(|(name, part)| (name.clone(), part))
            .collect(),
        Value::Array(parts) => (0..)
            .zip(parts)
            .map(|(n, part): (u32, _)| (n.to_string(), part))
            .collect(),
        _ => return vec![(path.to_owned(), value.clone())],
    };
    let below = parts
        .iter()
        .flat_map(|(name, part)| leaves(&format!("{path}.{name}"), part));
    below.collect()
}

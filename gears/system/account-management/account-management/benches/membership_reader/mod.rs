//! The benchmark, from an empty container to the report.
//!
//! * [`population`] says who is in which group.
//! * [`server`] starts `PostgreSQL`, and [`seed`] fills one database for each
//!   profile.
//! * [`replica`] has the reader that is measured. [`load`] offers the reads, and
//!   [`statements`] counts what each one sends.
//! * [`background`] keeps the pool or the server busy.
//! * [`stats`] turns the latencies into percentiles and a verdict, and
//!   [`report`] shows them.
//!
//! The profiles take turns in every repetition. So a machine that gets slower
//! during the run does not look like growth.

pub mod background;
pub mod load;
pub mod population;
pub mod replica;
pub mod report;
pub mod seed;
pub mod server;
pub mod settings;
pub mod statements;
pub mod stats;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use background::{Background, ResourceGroup};
use load::Call;
use population::{SIZES, Shape, TestUser};
use replica::{POOL, Read, Replica};
use report::{Host, Report, Run};
use server::{ReadCounts, Server};
use settings::Settings;
use stats::{MOST_PAGES, Percentiles, THRESHOLD};

/// The same load before each measurement. It is not in the numbers.
const WARM_UP: Duration = Duration::from_secs(1);
/// Only the reads alone have a threshold, so only they are repeated as often as a
/// result takes. Everything else is measured at most this often.
const WITHOUT_THRESHOLD: usize = 8;

/// What is measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    /// The reads alone. The requirement is about these.
    Reads,
    /// Other work of the replica takes every connection of the pool.
    BusyPool,
    /// Resource Group is busy on the same server.
    ResourceGroupTraffic,
    /// Users with as many groups as any configuration allows.
    Ceiling,
}

impl Scenario {
    pub const ALL: [Self; 4] = [
        Self::Reads,
        Self::BusyPool,
        Self::ResourceGroupTraffic,
        Self::Ceiling,
    ];

    fn repetitions(self, settings: &Settings) -> usize {
        match self {
            Self::Reads => settings.repetitions,
            Self::BusyPool | Self::ResourceGroupTraffic | Self::Ceiling => {
                settings.repetitions.min(WITHOUT_THRESHOLD)
            }
        }
    }

    /// The reads per second. One answer at the ceiling is as large as 170 of the
    /// others.
    fn rate(self, settings: &Settings) -> u32 {
        match self {
            Self::Ceiling => settings.rate.div_ceil(25),
            Self::Reads | Self::BusyPool | Self::ResourceGroupTraffic => settings.rate,
        }
    }
}

/// One server with a replica for each profile.
pub struct Bench {
    shape: Shape,
    resource_group: ResourceGroup,
    server: Server,
    pub replicas: Vec<Replica>,
    users: Arc<[TestUser]>,
    ceiling_users: Arc<[TestUser]>,
}

impl Bench {
    /// Start the server, and fill a database for each number of links.
    pub async fn prepare(shape: Shape, links: &[u64]) -> Result<Self> {
        statements::listen();
        let server = Server::start().await?;
        let needed = links.iter().map(|links| seed::expected_bytes(*links));
        server.demand_disk(needed.sum()).await?;
        let mut replicas = Vec::new();
        for links in links {
            progress(&format!("load {links} links"));
            replicas.push(Replica::new(&server, &shape, *links).await?);
        }
        Ok(Self {
            shape,
            resource_group: ResourceGroup::new(&server).await?,
            server,
            replicas,
            users: shape.test_users().into(),
            ceiling_users: shape.ceiling_users().into(),
        })
    }

    /// Every test user gets the right answer in every profile.
    pub async fn verify(&self) -> Result<()> {
        progress("check every answer");
        for replica in &self.replicas {
            for users in [&self.users, &self.ceiling_users] {
                let verified = replica.verify(users).await;
                verified.with_context(|| replica.name.clone())?;
            }
        }
        Ok(())
    }

    /// Every scenario for every profile, as often as [`Scenario::repetitions`]
    /// says.
    pub async fn measure(self, settings: &Settings) -> Result<Report> {
        let mut runs = Vec::new();
        for repetition in 1..=settings.repetitions {
            let scenarios = Scenario::ALL.into_iter();
            for scenario in scenarios.filter(|s| repetition <= s.repetitions(settings)) {
                progress(&format!(
                    "repetition {repetition} of {}: {scenario:?}",
                    scenario.repetitions(settings)
                ));
                // Whoever is always first could always find the better machine.
                let mut order: Vec<_> = self.replicas.iter().collect();
                if repetition % 2 == 0 {
                    order.reverse();
                }
                for replica in order {
                    let run = self.measure_once(settings, replica, scenario, repetition);
                    runs.push(run.await.with_context(|| replica.name.clone())?);
                }
            }
        }
        let server = self.server.facts().await?;
        let profiles = self.replicas.into_iter().map(|replica| replica.profile);
        let growth = report::growth(&settings.links, &runs);
        Ok(Report {
            host: Host::now(),
            server,
            pool: POOL,
            rate: settings.rate,
            window_seconds: settings.window.as_secs_f64(),
            repetitions: settings.repetitions,
            test_users: self.shape.test_users_per_size * SIZES.len(),
            profiles: profiles.collect(),
            threshold: THRESHOLD,
            most_pages: MOST_PAGES,
            verdict: report::verdict(&growth, &runs),
            growth,
            runs,
        })
    }

    async fn measure_once(
        &self,
        settings: &Settings,
        replica: &Replica,
        scenario: Scenario,
        repetition: usize,
    ) -> Result<Run> {
        let users = match scenario {
            Scenario::Ceiling => &self.ceiling_users,
            Scenario::Reads | Scenario::BusyPool | Scenario::ResourceGroupTraffic => &self.users,
        };
        let rate = scenario.rate(settings);
        replica.open_every_connection().await?;
        let background = match scenario {
            Scenario::Reads | Scenario::Ceiling => Background::none(),
            Scenario::BusyPool => Background::busy_pool(&replica.db, POOL),
            Scenario::ResourceGroupTraffic => Background::resource_group(&self.resource_group),
        };
        replica.offer_reads(users, rate, WARM_UP).await?;
        self.server.reset_counts().await?;
        let (begin, cpu_before) = (Instant::now(), self.server.cpu_seconds().await?);

        let calls = replica.offer_reads(users, rate, settings.window).await?;

        let cpu = self.server.cpu_seconds().await? - cpu_before;
        let cpus = cpu / begin.elapsed().as_secs_f64();
        let counts = self.server.read_counts(&replica.name).await?;
        background.stop().await?;

        let mut by_size = BTreeMap::new();
        if scenario != Scenario::Ceiling {
            for groups in SIZES {
                let calls = calls.iter().enumerate();
                let of_size = calls
                    .filter(|(number, _)| users[number % users.len()].groups.len() == groups)
                    .map(|(_, call)| call.latency);
                by_size.insert(groups, percentiles(of_size)?);
            }
        }
        let failures = || calls.iter().filter_map(|call| call.result.error.as_ref());
        let errors = failures().count();
        demand_equal_counts(&calls, errors, counts)?;
        let last = calls.iter().map(|call| call.ended).max();
        let statements: u32 = calls.iter().map(|call| call.result.sent.count).sum();
        let per_call = |total: i64| ratio(total, calls.len());
        Ok(Run {
            links: replica.profile.links,
            scenario,
            repetition,
            calls: calls.len(),
            errors,
            first_error: failures().next().cloned(),
            answered_per_second: ratio(calls.len() - errors, 1)
                / last.unwrap_or(WARM_UP).as_secs_f64(),
            latency: percentiles(calls.iter().map(|call| call.latency))?,
            by_size,
            connection_wait: percentiles(calls.iter().map(wait_for_a_connection))?,
            start_delay: percentiles(calls.iter().map(|call| call.delay))?,
            statements_per_call: per_call(statements.into()),
            hits_per_call: per_call(counts.hits),
            reads_per_call: per_call(counts.reads),
            server_ms: counts.mean_ms,
            cpus,
            host_load: Host::load(),
        })
    }
}

/// The driver counts the statements of each call, and the server counts the
/// reads that it has carried out. Neither knows of the other. After an error
/// nobody can say whether the server has got the statement.
fn demand_equal_counts(calls: &[Call<Read>], errors: usize, counts: ReadCounts) -> Result<()> {
    let sent: u32 = calls.iter().map(|call| call.result.sent.count).sum();
    ensure!(
        errors > 0 || i64::from(sent) == counts.calls,
        "the reads have sent {sent} statements, and the server has counted {}",
        counts.calls
    );
    Ok(())
}

/// The time of a call before its statement has a connection: the wait in the
/// queue of the pool, and the question to the connection whether it still works.
fn wait_for_a_connection(call: &Call<Read>) -> Duration {
    let own = call.latency.saturating_sub(call.delay);
    own.saturating_sub(call.result.sent.time)
}

fn percentiles(times: impl Iterator<Item = Duration>) -> Result<Percentiles> {
    let millis = times.map(|time| time.as_secs_f64() * 1e3);
    Percentiles::of(millis.collect()).context("nothing was measured; is the window too short?")
}

/// `NaN` for numbers that no run reaches.
fn ratio(total: impl TryInto<i32>, of: impl TryInto<i32>) -> f64 {
    let number = |n: Option<i32>| n.map_or(f64::NAN, f64::from);
    number(total.try_into().ok()) / number(of.try_into().ok())
}

fn progress(text: &str) {
    eprintln!("[{}] {text}", Host::load());
}

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicU32;
use std::time::Instant;

use futures_util::{TryStreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::*;

const PERIOD: Duration = Duration::from_secs(10);
const TTL: Duration = Duration::from_secs(30);
const GRACE: Duration = Duration::from_secs(30);
const OUTAGE_ROUNDS: u32 = 7;
const OUTAGE_INTERVAL: u32 = 10;
const SETUP_TTL: Duration = Duration::from_mins(15);

#[derive(Clone, Copy)]
struct Workload {
    instances: u32,
    rounds: u32,
    concurrency: usize,
    registration_concurrency: usize,
    outage: bool,
}

impl Workload {
    fn from_env() -> anyhow::Result<Self> {
        fn number(name: &str, default: u32) -> anyhow::Result<u32> {
            std::env::var(name).map_or(Ok(default), |value| {
                value.parse().with_context(|| format!("invalid {name}"))
            })
        }

        let outage = std::env::var("DIRECTORY_BENCH_OUTAGE").as_deref() == Ok("1");
        let instances = number("DIRECTORY_BENCH_INSTANCES", 100)?;
        let rounds = number("DIRECTORY_BENCH_ROUNDS", if outage { 10 } else { 6 })?;
        let concurrency = usize::try_from(number("DIRECTORY_BENCH_CONCURRENCY", 32)?)?;
        let registration_concurrency =
            usize::try_from(number("DIRECTORY_BENCH_REGISTRATION_CONCURRENCY", 3)?)?;
        ensure!(instances > 0 && concurrency > 0 && registration_concurrency > 0 && rounds > 0);
        ensure!(!outage || rounds >= OUTAGE_ROUNDS + 3);
        Ok(Self {
            instances,
            rounds,
            concurrency,
            registration_concurrency,
            outage,
        })
    }
}

type Version = (Uuid, u64, u64);
type Observed = parking_lot::Mutex<HashMap<Version, Instant>>;
type Requests = BTreeMap<String, u64>;
type InstanceResults = Vec<(DirectoryRecord, Heartbeats)>;

fn version(record: &DirectoryRecord) -> Version {
    (
        record.instance.instance_id,
        record.generation,
        record.revision,
    )
}

async fn register(
    writer: &CacheDirectoryBackend,
    id: Uuid,
    ttl: Duration,
) -> anyhow::Result<DirectoryRecord> {
    Ok(writer
        .register(
            instance(GEAR, id, SERVICE, ReportedState::Serving),
            RegistrationRequest {
                session_id: Uuid::now_v7(),
                lease: None,
            },
            ttl,
            GRACE,
        )
        .await?)
}

async fn heartbeat(
    writer: &CacheDirectoryBackend,
    current: &DirectoryRecord,
) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
    writer
        .heartbeat(
            GEAR,
            current.instance.instance_id,
            current.owner(),
            ReportedState::Serving,
            TTL,
            GRACE,
        )
        .await
}

pub(super) fn configure_api_audit(directory: &Path) -> anyhow::Result<()> {
    std::fs::write(
        directory.join("config.yaml"),
        "kube-apiserver-arg:\n  - audit-policy-file=/etc/rancher/k3s/directory-audit-policy.yaml\n  - audit-log-path=/etc/rancher/k3s/directory-audit.jsonl\n",
    )
    .context("write k3s audit configuration")?;
    std::fs::write(
        directory.join("directory-audit-policy.yaml"),
        "apiVersion: audit.k8s.io/v1\nkind: Policy\nomitStages: [RequestReceived]\nrules:\n  - level: Metadata\n    verbs: [delete]\n    resources:\n      - group: cluster.cf-gears.io\n        resources: [clustercacheentries]\n",
    )
    .context("write cache DELETE audit policy")
}

pub(super) async fn print_k3s_diagnostics(
    directory: &Path,
    container: &testcontainers::ContainerAsync<testcontainers_modules::k3s::K3s>,
) {
    match std::fs::read_to_string(directory.join("directory-audit.jsonl")) {
        Ok(audit) => {
            for event in audit
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            {
                let status = &event["responseStatus"];
                if status["code"].as_u64().is_some_and(|code| code >= 400) {
                    eprintln!(
                        "DIRECTORY_BENCH_K3S_AUDIT {}",
                        json!({
                            "time": event["stageTimestamp"],
                            "name": event["objectRef"]["name"],
                            "code": status["code"],
                            "reason": status["reason"],
                            "message": status["message"],
                        })
                    );
                }
            }
        }
        Err(error) => eprintln!("benchmark could not read k3s DELETE audit log: {error:#}"),
    }

    match tokio::time::timeout(Duration::from_secs(5), container.stderr_to_vec()).await {
        Ok(Ok(log)) => {
            let log = String::from_utf8_lossy(&log);
            let errors: Vec<_> = log
                .lines()
                .filter(|line| {
                    line.starts_with('E')
                        || line.contains("level=error")
                        || line.contains("clustercacheentries")
                })
                .collect();
            for line in errors.iter().skip(errors.len().saturating_sub(40)) {
                eprintln!("DIRECTORY_BENCH_K3S_STDERR {line}");
            }
        }
        Ok(Err(error)) => eprintln!("benchmark could not read k3s stderr: {error:#}"),
        Err(error) => eprintln!("benchmark k3s stderr read timed out: {error:#}"),
    }
}

async fn api_requests(client: &kube::Client) -> anyhow::Result<Requests> {
    let request = http::Request::get("/metrics").body(Vec::new())?;
    let body = client.request_text(request).await?;
    let mut counts = Requests::new();
    for line in body.lines().filter_map(|line| {
        line.strip_prefix("apiserver_request_total{")
            .and_then(|sample| sample.split_once("} "))
    }) {
        let (labels, sample) = line;
        let label = |key: &str| {
            labels
                .split(',')
                .find_map(|field| field.split_once('=').filter(|(name, _)| *name == key))
                .map(|(_, value)| value.trim_matches('"'))
        };
        if label("group") == Some("cluster.cf-gears.io")
            && label("resource") == Some("clustercacheentries")
        {
            let verb = label("verb").context("missing request verb")?;
            let code = label("code").context("missing response code")?;
            let count = sample.parse::<u64>().or_else(|_| {
                // Prometheus emits larger counters in scientific notation.
                let (base, exponent) = sample
                    .split_once('e')
                    .context("invalid Prometheus counter")?;
                let (whole, fractional) = base.split_once('.').unwrap_or((base, ""));
                let exponent = exponent.parse::<u32>()?;
                let decimal_places = u32::try_from(fractional.len())?;
                let scale = exponent
                    .checked_sub(decimal_places)
                    .and_then(|power| 10_u64.checked_pow(power))
                    .context("non-integer Prometheus counter")?;
                format!("{whole}{fractional}")
                    .parse::<u64>()?
                    .checked_mul(scale)
                    .context("Prometheus counter overflow")
            })?;
            *counts.entry(format!("{verb}/{code}")).or_default() += count;
        }
    }
    ensure!(
        !counts.is_empty(),
        "cache resource counters missing from /metrics"
    );
    Ok(counts)
}

#[derive(Default, PartialEq, Eq)]
enum OutageRecovery {
    #[default]
    Inactive,
    AwaitingAbsence(u64),
    AwaitingRegistration(u64),
    AwaitingRenewal(u64),
    Recovered,
    LateRenewal,
}

impl OutageRecovery {
    fn record_absence(&mut self) -> bool {
        if let Self::AwaitingAbsence(generation) = *self {
            *self = Self::AwaitingRegistration(generation);
            return true;
        }
        false
    }

    fn record_registration(&mut self, generation: u64) {
        if let Self::AwaitingRegistration(expired) = *self
            && generation > expired
        {
            *self = Self::AwaitingRenewal(generation);
        }
    }

    fn record_renewal(&mut self, generation: u64) {
        match *self {
            Self::AwaitingAbsence(_) => *self = Self::LateRenewal,
            Self::AwaitingRenewal(replacement) if replacement == generation => {
                *self = Self::Recovered;
            }
            _ => {}
        }
    }
}

fn verify_outage(expected: u32, recovered: u32, late_renewals: u32) -> anyhow::Result<()> {
    ensure!(
        late_renewals == 0,
        "{late_renewals} expired registrations were renewed"
    );
    ensure!(
        recovered == expected,
        "only {recovered} of {expected} expired registrations completed recovery"
    );
    Ok(())
}

#[test]
fn outage_requires_absence_fresh_registration_and_renewal() -> anyhow::Result<()> {
    let mut late = OutageRecovery::AwaitingAbsence(42);
    late.record_renewal(42);
    assert!(matches!(late, OutageRecovery::LateRenewal));
    assert!(verify_outage(1, 0, u32::from(late == OutageRecovery::LateRenewal)).is_err());

    let mut recovery = OutageRecovery::AwaitingAbsence(42);
    assert!(recovery.record_absence());
    recovery.record_registration(42);
    recovery.record_renewal(42);
    assert!(verify_outage(1, u32::from(recovery == OutageRecovery::Recovered), 0).is_err());
    recovery.record_registration(43);
    assert!(verify_outage(1, u32::from(recovery == OutageRecovery::Recovered), 0).is_err());
    recovery.record_renewal(43);
    verify_outage(1, u32::from(recovery == OutageRecovery::Recovered), 0)
}

#[derive(Default)]
struct Heartbeats {
    successful: Vec<(Version, Instant, Instant)>,
    latency: Vec<Duration>,
    schedule_delay: Vec<Duration>,
    skipped: u32,
    absent: u32,
    unexpected_absence: u32,
    errors: u32,
    reregistered: u32,
    unexpected_reregistrations: u32,
    outage_recovery: OutageRecovery,
}

async fn drive_instance(
    writer: &CacheDirectoryBackend,
    heartbeat_slots: &Semaphore,
    registration_slots: &Semaphore,
    workload: Workload,
    index: u32,
    origin: tokio::time::Instant,
    mut current: DirectoryRecord,
) -> (DirectoryRecord, Heartbeats) {
    let mut result = Heartbeats::default();
    let fault_target = workload.outage && index.is_multiple_of(OUTAGE_INTERVAL);
    let mut recreate: Option<bool> = None;
    for round in 0..workload.rounds {
        if fault_target && round < OUTAGE_ROUNDS {
            result.skipped += 1;
            continue;
        }
        let scheduled = origin + PERIOD * round + PERIOD * index / workload.instances;
        tokio::time::sleep_until(scheduled).await;
        if let Some(expected_expiry) = recreate {
            let Ok(_slot) = registration_slots.acquire().await else {
                unreachable!("registration semaphore is open");
            };
            match register(writer, current.instance.instance_id, TTL).await {
                Ok(record) => {
                    result.reregistered += 1;
                    result.unexpected_reregistrations += u32::from(!expected_expiry);
                    result
                        .outage_recovery
                        .record_registration(record.generation);
                    current = record;
                    recreate = None;
                }
                Err(error) => {
                    result.errors += 1;
                    eprintln!("benchmark re-registration failed: {error:#}");
                }
            }
            continue;
        }

        let Ok(_slot) = heartbeat_slots.acquire().await else {
            unreachable!("heartbeat semaphore is open");
        };
        if fault_target
            && round == OUTAGE_ROUNDS
            && current.lease_expires_at + GRACE <= SystemTime::now()
        {
            result.outage_recovery = OutageRecovery::AwaitingAbsence(current.generation);
        }
        let began = Instant::now();
        result
            .schedule_delay
            .push(began.saturating_duration_since(scheduled.into_std()));
        let outcome = heartbeat(writer, &current).await;
        let completed = Instant::now();
        result
            .latency
            .push(completed.saturating_duration_since(began));
        match outcome {
            Ok(Some(record)) => {
                result.successful.push((version(&record), began, completed));
                result.outage_recovery.record_renewal(record.generation);
                current = record;
            }
            Ok(None) => {
                result.absent += 1;
                let expected_expiry = result.outage_recovery.record_absence();
                result.unexpected_absence += u32::from(!expected_expiry);
                recreate = Some(expected_expiry);
            }
            Err(error) => {
                result.errors += 1;
                if result.errors == 1 {
                    eprintln!("benchmark heartbeat failed: {error:#}");
                }
            }
        }
    }
    (current, result)
}

// This workload measures a continuously connected raw watch. An eventual
// snapshot repair must not turn a delivery regression into a passing run.
fn verify_delivery(
    ended: bool,
    errors: u32,
    missing: usize,
    requests: &Requests,
) -> anyhow::Result<()> {
    ensure!(
        !ended && errors == 0 && missing == 0,
        "watch ended={ended}, stream errors={errors}, missing renewals={missing}"
    );
    for (status, count) in requests {
        ensure!(
            !status.contains("/5") || *count == 0,
            "cache API returned {status} {count} times"
        );
    }
    Ok(())
}

#[test]
fn benchmark_rejects_lag_and_server_errors_even_after_snapshot_recovery() {
    let mut requests = Requests::from([("DELETE/404".to_owned(), 10)]);
    assert!(verify_delivery(false, 0, 0, &requests).is_ok());
    assert!(verify_delivery(true, 0, 0, &requests).is_err());
    assert!(verify_delivery(false, 1, 0, &requests).is_err());
    assert!(verify_delivery(false, 0, 1, &requests).is_err());
    requests.insert("DELETE/500".to_owned(), 1);
    assert!(verify_delivery(false, 0, 0, &requests).is_err());
}

fn percentiles(mut samples: Vec<Duration>) -> Value {
    samples.sort_unstable();
    let at = |percent: usize| {
        let index = (samples.len() * percent).div_ceil(100).saturating_sub(1);
        samples
            .get(index)
            .map(|value| value.as_secs_f64() * 1_000.0)
    };
    json!({ "samples": samples.len(), "p50": at(50), "p95": at(95), "p99": at(99) })
}

async fn run_workload(
    workload: Workload,
    writer: &CacheDirectoryBackend,
    reader: &CacheDirectoryBackend,
    client: &kube::Client,
) -> anyhow::Result<()> {
    // Bootstrap the shared service claim before starting parallel setup.
    let first = register(writer, Uuid::new_v4(), SETUP_TTL).await?;
    let registered = stream::iter(1..workload.instances)
        .map(|_| register(writer, Uuid::new_v4(), SETUP_TTL))
        .buffer_unordered(workload.registration_concurrency)
        .try_collect::<Vec<_>>()
        .await?;
    let registered = stream::iter(std::iter::once(first).chain(registered))
        .map(|record| async move {
            heartbeat(writer, &record)
                .await?
                .context("registration missing during warm-up")
        })
        .buffer_unordered(workload.concurrency)
        .try_collect::<Vec<_>>()
        .await?;

    let mut changes = reader.changes().await?;
    let started = Instant::now();
    let initial = reader.load_all(GRACE).await?;
    ensure!(
        initial.len() == registered.len(),
        "reader setup lost registrations"
    );
    let manager = Arc::new(toolkit::runtime::GearManager::new().with_lease_policy(TTL, GRACE));
    let replica = crate::replica::DirectoryReplica::new(Arc::clone(&manager));
    replica.replace_snapshot(initial, started);
    let observed = Arc::new(Observed::default());
    let errors = Arc::new(AtomicU32::new(0));
    let watch = tokio::spawn({
        let observed = Arc::clone(&observed);
        let errors = Arc::clone(&errors);
        async move {
            while let Some(event) = changes.next().await {
                let renewal = match &event {
                    Ok(DirectoryChange::Upsert(record) | DirectoryChange::Renew(record)) => {
                        Some(version(record))
                    }
                    Ok(_) => None,
                    Err(error) => {
                        eprintln!("benchmark watch error: {error:#}");
                        None
                    }
                };
                if !crate::gear::apply_feed_item(&replica, Some(event)) {
                    errors.fetch_add(1, Ordering::Relaxed);
                } else if let Some(key) = renewal {
                    observed.lock().entry(key).or_insert_with(Instant::now);
                }
            }
        }
    });
    let measured = measure(workload, writer, client, registered, &observed).await;
    let watch_ended = watch.is_finished();
    watch.abort();
    drop(watch.await);
    let watch_errors = errors.load(Ordering::Relaxed);
    let (results, requests, elapsed) = measured?;
    // Check the replica before reading the authoritative snapshot. A snapshot
    // must not conceal a missing service in the live watch projection.
    let visible = manager.instances_of(GEAR);
    let final_snapshot = reader.load_all(GRACE).await?;
    report(
        workload,
        &results,
        &requests,
        elapsed,
        &observed,
        &final_snapshot,
        watch_ended,
        watch_errors,
    )?;
    ensure!(
        visible.len() == results.len()
            && visible
                .iter()
                .all(|instance| instance.grpc_services.contains_key(SERVICE)),
        "reader lost registrations or confirmed gRPC services"
    );
    Ok(())
}

async fn measure(
    workload: Workload,
    writer: &CacheDirectoryBackend,
    client: &kube::Client,
    registered: Vec<DirectoryRecord>,
    observed: &Observed,
) -> anyhow::Result<(InstanceResults, Requests, Duration)> {
    let before = api_requests(client).await?;
    let origin = tokio::time::Instant::now() + Duration::from_millis(100);
    let heartbeat_slots = Semaphore::new(workload.concurrency);
    let registration_slots = Semaphore::new(workload.registration_concurrency);
    let results = stream::iter((0..workload.instances).zip(registered))
        .map(|(index, record)| {
            drive_instance(
                writer,
                &heartbeat_slots,
                &registration_slots,
                workload,
                index,
                origin,
                record,
            )
        })
        .buffer_unordered(usize::try_from(workload.instances)?)
        .collect::<Vec<_>>()
        .await;
    let elapsed = origin.elapsed();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        let complete = {
            let observed = observed.lock();
            results.iter().all(|(_, outcome)| {
                outcome
                    .successful
                    .iter()
                    .all(|(key, _, _)| observed.contains_key(key))
            })
        };
        if complete {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Include API calls made while draining the watch.
    let after = api_requests(client).await?;
    let delta = after
        .into_iter()
        .map(|(key, value)| {
            let delta = value.saturating_sub(before.get(&key).copied().unwrap_or_default());
            (key, delta)
        })
        .filter(|(_, delta)| *delta > 0)
        .collect();

    Ok((results, delta, elapsed))
}

#[expect(
    clippy::too_many_arguments,
    reason = "single report combines independent workload measurements"
)]
fn report(
    workload: Workload,
    results: &[(DirectoryRecord, Heartbeats)],
    requests: &Requests,
    elapsed: Duration,
    observed: &Observed,
    final_snapshot: &[DirectoryRecord],
    watch_ended: bool,
    watch_errors: u32,
) -> anyhow::Result<()> {
    let sum = |field: fn(&Heartbeats) -> u32| {
        results.iter().map(|(_, result)| field(result)).sum::<u32>()
    };
    let successful = results.iter().flat_map(|(_, result)| &result.successful);
    let success_count = successful.clone().count();
    let watch_from_start = successful
        .clone()
        .filter_map(|(key, start, _)| {
            observed
                .lock()
                .get(key)
                .map(|seen| seen.saturating_duration_since(*start))
        })
        .collect::<Vec<_>>();
    let watch_after_response = successful
        .filter_map(|(key, _, complete)| {
            observed
                .lock()
                .get(key)
                .map(|seen| seen.saturating_duration_since(*complete))
        })
        .collect::<Vec<_>>();
    let missing_events = success_count - watch_from_start.len();
    let available: HashMap<_, _> = final_snapshot
        .iter()
        .map(|record| (record.instance.instance_id, version(record)))
        .collect();
    let now = SystemTime::now();
    let lost = results
        .iter()
        .filter(|(record, _)| {
            available.get(&record.instance.instance_id) != Some(&version(record))
                || record.lease_expires_at + GRACE <= now
        })
        .count();
    let unavailable = sum(|r| r.errors);
    let unexpected_absence = sum(|r| r.unexpected_absence);
    let expired = if workload.outage {
        workload.instances.div_ceil(OUTAGE_INTERVAL)
    } else {
        0
    };
    let recovered = sum(|r| u32::from(r.outage_recovery == OutageRecovery::Recovered));
    let late_renewals = sum(|r| u32::from(r.outage_recovery == OutageRecovery::LateRenewal));
    let errors_with_code = |code: &str| {
        requests
            .iter()
            .filter_map(|(key, count)| key.ends_with(code).then_some(*count))
            .sum::<u64>()
    };
    let writes = requests
        .iter()
        .filter_map(|(key, count)| {
            (key.starts_with("PUT/2")
                || key.starts_with("PATCH/2")
                || key.starts_with("POST/2")
                || key.starts_with("DELETE/2"))
            .then_some(*count)
        })
        .sum::<u64>();
    let attempts = results.iter().map(|(_, r)| r.latency.len()).sum::<usize>();
    let attempt_count = u32::try_from(attempts)?;
    let per_attempt = |count: u64| {
        let count = u32::try_from(count).ok()?;
        (attempt_count > 0).then(|| f64::from(count) / f64::from(attempt_count))
    };
    println!(
        "DIRECTORY_BENCH {}",
        json!({
            "instances": workload.instances,
            "rounds": workload.rounds,
            "replicas": 2,
            "writer_replicas": 1,
            "concurrency_limit": workload.concurrency,
            "registration_concurrency_limit": workload.registration_concurrency,
            "period_s": PERIOD.as_secs(),
            "elapsed_s": elapsed.as_secs_f64(),
            "ttl_s": TTL.as_secs(),
            "grace_s": GRACE.as_secs(),
            "outage": workload.outage,
            "outage_targets": expired,
            "outage_recovered": recovered,
            "outage_late_renewals": late_renewals,
            "heartbeat_attempts": attempts,
            "heartbeat_successes": success_count,
            "skipped_heartbeats": sum(|r| r.skipped),
            "heartbeat_absent": sum(|r| r.absent),
            "unexpected_absences": unexpected_absence,
            "operation_errors": unavailable,
            "reregistrations": sum(|r| r.reregistered),
            "unexpected_reregistrations": sum(|r| r.unexpected_reregistrations),
            "missing_or_stale_final_registrations": lost,
            "watch_ended": watch_ended,
            "watch_stream_errors": watch_errors,
            "watch_missing_events": missing_events,
            "heartbeat_ms": percentiles(results.iter().flat_map(|(_, r)| r.latency.iter().copied()).collect()),
            "schedule_delay_ms": percentiles(results.iter().flat_map(|(_, r)| r.schedule_delay.iter().copied()).collect()),
            "watch_from_start_ms": percentiles(watch_from_start),
            "watch_after_response_ms": percentiles(watch_after_response),
            "api_requests_by_verb_status": requests,
            "api_requests_per_heartbeat": per_attempt(requests.values().sum()),
            "successful_api_mutations_per_heartbeat": per_attempt(writes),
            "api_conflicts_409": errors_with_code("/409"),
            "api_throttled_429": errors_with_code("/429"),
        })
    );
    verify_outage(expired, recovered, late_renewals)?;
    verify_delivery(watch_ended, watch_errors, missing_events, requests)?;
    ensure!(lost == 0, "missing or stale registrations after workload");
    ensure!(
        unavailable == 0 && unexpected_absence == 0,
        "unexpected operation failures"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in real k3s Directory heartbeat load benchmark"]
async fn k8s_directory_heartbeat_benchmark() -> anyhow::Result<()> {
    let workload = Workload::from_env()?;
    let diagnostics = std::env::var("DIRECTORY_BENCH_K3S_DIAGNOSTICS").as_deref() == Ok("1");
    with_k3s(diagnostics, |config| async move {
        let client = kube::Client::try_from(config.clone())?;
        let (writer_cache, writer_plugin) = k8s_plugin(config.clone()).await?;
        let writer = CacheDirectoryBackend::new(writer_cache, GRACE)?;
        let result = async {
            let (reader_cache, reader_plugin) = k8s_plugin(config).await?;
            let result = async {
                let reader = CacheDirectoryBackend::new(reader_cache, GRACE)?;
                run_workload(workload, &writer, &reader, &client).await
            }
            .await;
            reader_plugin.stop().await;
            result
        }
        .await;
        writer_plugin.stop().await;
        result
    })
    .await
}

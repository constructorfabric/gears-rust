//! `eb-perf-loadgen --phase <file> --replica <i> --replicas <n> --report <file>`

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use eb_perf_loadgen::error::{EXIT_FAILED, LoadgenError, RunEnd};
use eb_perf_loadgen::phase::{PhaseSpec, ReplicaSlot};
use eb_perf_loadgen::producer::{Pacing, ProducerCore};
use eb_perf_loadgen::report::{Report, write_report};
use eb_perf_loadgen::tokens::{AuthDocument, TokenError, TokenManager};
use eb_perf_loadgen::{consumer, producer};
use event_broker_sdk::rest::RestBroker;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The stderr line printed once the signal listeners are set up.
const READY: &str = "eb-perf-loadgen: ready";

/// Runs this replica's share of one perf-suite phase against the broker and
/// writes its correctness report.
#[derive(Debug, Parser)]
#[command(name = "eb-perf-loadgen")]
struct Cli {
    /// The phase file the runner wrote.
    #[arg(long)]
    phase: PathBuf,
    /// This process's replica index, from 0.
    #[arg(long)]
    replica: u32,
    /// How many loadgen processes share the phase.
    #[arg(long)]
    replicas: u32,
    /// Where to write the JSON report.
    #[arg(long)]
    report: PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(err.exit_code())
        }
    }
}

/// Reads `EB_PERF_AUTH`, builds the token manager and mints every worker and every user
/// the phase's identity class binds, so a bad identity fails before any producer or
/// consumer exists.
async fn token_manager(spec: &PhaseSpec) -> Result<TokenManager, TokenError> {
    let path = std::env::var("EB_PERF_AUTH").map_err(|_| {
        TokenError::Config("environment variable EB_PERF_AUTH is not set".to_owned())
    })?;
    let text = std::fs::read_to_string(&path)
        .map_err(|err| TokenError::Config(format!("reading EB_PERF_AUTH {path}: {err}")))?;
    let document: AuthDocument = serde_json::from_str(&text)
        .map_err(|err| TokenError::Config(format!("parsing EB_PERF_AUTH {path}: {err}")))?;
    let manager = TokenManager::from_document(document, &|name| std::env::var(name).ok())?;
    manager.prime(spec).await?;
    Ok(manager)
}

async fn run(cli: Cli) -> Result<ExitCode, LoadgenError> {
    let spec = Arc::new(PhaseSpec::load(&cli.phase)?);
    let slot = ReplicaSlot::new(cli.replica, cli.replicas)?;
    let manager = match token_manager(&spec).await {
        Ok(manager) => Arc::new(manager),
        Err(err) => {
            eprintln!("eb-perf-loadgen: {err}");
            return Ok(ExitCode::from(EXIT_FAILED));
        }
    };
    eprintln!("eb-perf-loadgen: tokens ready");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // Armed before any client is built, so a signal while clients are built still stops the run
    // with a report.
    let listeners = listen_for_interrupts(&Arc::new(shutdown_tx));

    // Producers' clients are built before any task starts, so a failure here leaves no producer
    // or consumer running; each consumer task builds its own client when it starts. Each producer
    // and group gets its own client: one client sheds requests beyond 100 in flight.
    let mut producers = Vec::new();
    if let Some(spec_producers) = &spec.producers {
        for index in slot.owned(spec_producers.count) {
            producers.push((
                ProducerCore::new(&spec, index)?,
                RestBroker::new(spec.broker_url.clone())?,
            ));
        }
    }
    let pacing = Pacing::for_phase(&spec);
    let request_timeout = Duration::from_millis(spec.request_timeout_ms);
    let producer_tasks: Vec<_> = producers
        .into_iter()
        .map(|(core, broker)| {
            tokio::spawn(producer::run(
                core,
                broker,
                pacing,
                request_timeout,
                shutdown_rx.clone(),
                Arc::clone(&manager),
            ))
        })
        .collect();
    let groups = spec
        .consumers
        .as_ref()
        .map_or_else(Vec::new, |consumers| slot.owned(consumers.groups));
    let consumer_tasks: Vec<_> = groups
        .into_iter()
        .map(|group| {
            tokio::spawn(consumer::run(
                Arc::clone(&spec),
                group,
                shutdown_rx.clone(),
                Arc::clone(&manager),
            ))
        })
        .collect();

    let mut task_failed = false;
    let mut report = Report {
        run_id: spec.run_id,
        phase: spec.phase.index,
        replica: cli.replica,
        replicas: cli.replicas,
        producers: Vec::new(),
        consumers: Vec::new(),
    };
    for task in producer_tasks {
        match task.await {
            Ok(producer) => report.producers.push(producer),
            Err(err) => {
                eprintln!("a producer task failed, its report is lost: {err}");
                task_failed = true;
            }
        }
    }
    for task in consumer_tasks {
        match task.await {
            Ok(consumer) => report.consumers.push(consumer),
            Err(err) => {
                eprintln!("a consumer task failed, its report is lost: {err}");
                task_failed = true;
            }
        }
    }
    let interrupted = *shutdown_rx.borrow();
    write_report(&cli.report, &report)?;
    for listener in listeners {
        listener.abort();
    }
    Ok(ExitCode::from(
        RunEnd {
            task_failed,
            interrupted,
        }
        .exit_code(),
    ))
}

/// Turns SIGINT and SIGTERM into `shutdown`, then prints [`READY`]. Both
/// listeners stay armed until the caller aborts them; a repeated signal only
/// logs, so it cannot cut the report write short. A listener that cannot be
/// installed is logged and the other one still works.
#[cfg(unix)]
fn listen_for_interrupts(shutdown: &Arc<watch::Sender<bool>>) -> Vec<JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut listeners = Vec::new();
    for (name, kind) in [
        ("SIGINT", SignalKind::interrupt()),
        ("SIGTERM", SignalKind::terminate()),
    ] {
        match signal(kind) {
            Ok(mut stream) => {
                let shutdown = Arc::clone(shutdown);
                listeners.push(tokio::spawn(async move {
                    while stream.recv().await.is_some() {
                        if shutdown.send_replace(true) {
                            eprintln!("{name} again: already stopping, still writing the report");
                        } else {
                            eprintln!("{name}: stopping and writing the report");
                        }
                    }
                }));
            }
            Err(err) => eprintln!("cannot listen for {name}, it is not handled: {err}"),
        }
    }
    eprintln!("{READY}");
    listeners
}

/// Turns Ctrl-C into `shutdown`, then prints [`READY`]. The handler is
/// installed when the task first runs, so the ready line can come just before
/// it.
#[cfg(not(unix))]
fn listen_for_interrupts(shutdown: &Arc<watch::Sender<bool>>) -> Vec<JoinHandle<()>> {
    let shutdown = Arc::clone(shutdown);
    let listener = tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            if shutdown.send_replace(true) {
                eprintln!("Ctrl-C again: already stopping, still writing the report");
            } else {
                eprintln!("Ctrl-C: stopping and writing the report");
            }
        }
    });
    eprintln!("{READY}");
    vec![listener]
}

//! The `eventctl consume` run: resolve, prepare, subscribe, clean up.

use std::time::Duration;

use chrono::{DateTime, Utc};
use std::sync::Arc;

use event_broker_sdk::ConsumerBuilder;
use event_broker_sdk::ConsumerGroupId;
use event_broker_sdk::ConsumerGroupRef;
use event_broker_sdk::CreateConsumerGroupRequest;
use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::EventBrokerError;
use event_broker_sdk::EventTypeQuery;
use event_broker_sdk::GtsIdPattern;
use event_broker_sdk::GtsInstanceId;
use event_broker_sdk::GtsTypeId;
use event_broker_sdk::Position;
use event_broker_sdk::Sequence;
use event_broker_sdk::SubscriptionInterest;
use event_broker_sdk::rest::RestBroker;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;
use toolkit_security::SecurityContext;

use crate::cli::GlobalArgs;
use crate::consume::args::ConsumeArgs;
use crate::consume::args::ConsumeScope;
use crate::consume::ephemeral_group::AfterDelete;
use crate::consume::ephemeral_group::EphemeralGroups;
use crate::consume::ephemeral_group::JournalLock;
use crate::consume::ephemeral_group::after_delete;
use crate::consume::positions::StartPosition;
use crate::consume::positions::parse_position;
use crate::consume::print_handler::PrintHandler;
use crate::consume::print_handler::PrintLimit;
use crate::consume::run_end::CauseContext;
use crate::consume::run_end::cause_failure;
use crate::consume::run_offsets::RunOffsets;
use crate::context::{ContextResolver, Environment, Flags, ResolvedContext, StdoutKind};
use crate::exit::{BrokerFailure, CliError, ExitCode, StderrLine};
use crate::identity::IdentitySource;
use crate::output::OutputFormat;
use crate::signals::{Signal, Signals};
use crate::signin::Credential;
use crate::transport::CallLog;

/// The whole exit cleanup is bounded by this: whatever is left when it fires
/// is abandoned, its journal file stays, and the next run's sweep retries.
const CLEANUP_BOUND: Duration = Duration::from_secs(5);

/// The line a creator failure leaves on stderr: the run goes on without a
/// journal, and a killed run then leaves its group behind.
const NOT_JOURNALED: &str = "this run's group is not journaled; a killed run leaves it behind";

/// The line a kept journal file leaves on stderr: the delete did not say the
/// group is gone, so the next run's sweep retries it.
const KEPT: &str = "its journal file is kept for the next run's sweep";

/// Why the sweep was skipped: the journal could not be read, so no dead
/// run's group is deleted this time.
const SWEEP_SKIPPED: &str = "the group journal cannot be read; no dead run's group is deleted";

/// How a `consume` run ended.
#[derive(Debug)]
pub enum ConsumeEnd {
    /// Ended by `signal`; the exit is 128 plus its number.
    Signal(Signal),
    /// Nothing printed for the idle timeout. `requested` is the `--count`
    /// the run was given, if any.
    Idle {
        /// How many events were printed before the idle timeout.
        printed: u64,
        /// The `--count` the run was given, if any.
        requested: Option<u64>,
    },
    /// The `--count` was reached: exactly that many events were printed.
    Count,
    /// The run's stdout ended: `kind` is the write failure's kind, a
    /// `BrokenPipe` when the reader stopped reading.
    OutputClosed(std::io::ErrorKind),
    /// The consumer ended by itself, before any end of the CLI's: `Ok` is
    /// `run_blocking`'s own result, `Err` a task that ended without one (it
    /// panicked). `cause` is what the run's cause text reads.
    RunEnded {
        /// The consumer task's end.
        result: Result<Result<(), EventBrokerError>, tokio::task::JoinError>,
        /// What the run's cause text reads about the run.
        cause: CauseContext,
    },
    /// The prepare phase failed; `main` reports the error like any
    /// command's.
    PrepareFailed(CliError),
}

/// How the consumer's task ended, as its joined result reports. A CLI end
/// that cancels the run learns the result in the cleanup; a run the SDK
/// ended by itself carries it in the [`ConsumeEnd::RunEnded`].
#[derive(Debug)]
pub enum RunOutcome {
    /// The task returned `run_blocking`'s result.
    Finished(Result<(), EventBrokerError>),
    /// The task ended without a result: it panicked.
    Panicked,
}

/// The rule a CLI end keeps over the run it cancelled: the CLI end's exit
/// wins, and a failure that raced the cancel is warned once on stderr with
/// the same reading a run the SDK ended gets, mirroring the biased cancel
/// arm inside `run_blocking`. A run the SDK ended by itself (`RunEnded`) is
/// not a raced failure: its own cause decides the exit, and [`ConsumeEnd`]
/// carries the line.
#[must_use]
pub fn reconcile(
    end: &ConsumeEnd,
    outcome: &RunOutcome,
    cause: CauseContext,
) -> (ExitCode, Option<CliError>) {
    if matches!(end, ConsumeEnd::RunEnded { .. }) {
        return (end.exit_code(), None);
    }
    let code = end.exit_code();
    match outcome {
        RunOutcome::Finished(Err(error)) => (code, Some(cause_failure(error, cause))),
        RunOutcome::Finished(Ok(())) | RunOutcome::Panicked => (code, None),
    }
}

/// What the run's cause text reads, from the resolved identity and
/// credential: whether the token is past its `expires_at`, measured at
/// `now`, and whether the credential renews by itself.
fn cause_context(resolved: &ResolvedContext, now: DateTime<Utc>) -> CauseContext {
    CauseContext {
        token_expired: match resolved.identity().source() {
            IdentitySource::TokenClaims { expires_at, .. } => now > *expires_at,
            IdentitySource::Context => false,
        },
        // A static bearer never renews; a credential kind that renews by
        // itself (client credentials, a password grant) sets this once the
        // sign-in gains it, and its renewal can be the failure a transport
        // cause reports.
        client_credentials: !matches!(resolved.credential(), Credential::StaticBearer(_)),
    }
}

/// The buffering one consume run sets on its consumer: the SDK default's 80%
/// and 50% marks, so a run that falls behind is shed early instead of
/// buffering two hundred events it cannot print.
#[must_use]
pub fn consumer_buffering() -> event_broker_sdk::ConsumerBuffering {
    event_broker_sdk::ConsumerBuffering {
        partition_capacity: 64,
        high_watermark: 51,
        low_watermark: 32,
    }
}

/// The client agent every consume run sends, on the group create and on the
/// JOIN.
#[must_use]
pub fn client_agent() -> String {
    format!("eventctl/{}", env!("CARGO_PKG_VERSION"))
}

/// What the prepare phase has done while it ran, kept outside its future so
/// a dropped prepare (a signal or the idle deadline) leaves a create still
/// in flight, and the journal and its lock, behind for the cleanup.
#[derive(Debug, Default)]
pub struct PrepareProgress {
    /// The journal of the run's context, when the process has a data dir to
    /// write it to.
    journal: Option<EphemeralGroups>,
    /// The lock on the recorded group's journal file, held until the run's
    /// end: the sweep reads its file as alive while the run is.
    journal_lock: Option<JournalLock>,
    /// The group id once its create answered.
    group: Option<ConsumerGroupId>,
    /// The answer of a create still in flight.
    creating: Option<oneshot::Receiver<Result<ConsumerGroupId, BrokerFailure>>>,
}

impl PrepareProgress {
    /// The create's answer, awaited through `self` so a drop leaves the
    /// receiver here for the cleanup: `None` when no create was started, or
    /// when its task ended without answering.
    async fn created(&mut self) -> Option<Result<ConsumerGroupId, BrokerFailure>> {
        let answer = self.creating.as_mut()?.await.ok()?;
        self.creating = None;
        Some(answer)
    }
}

/// What the prepare phase resolved for the run phase.
struct Prepared {
    /// The topics the run reads: each `--topic` as given, plus one per
    /// distinct `--type`.
    topics: Vec<GtsInstanceId>,
    /// One pair per distinct `--type`, in order: the type id and the topic
    /// its filtered read named.
    typed: Vec<(GtsTypeId, GtsInstanceId)>,
    /// The ephemeral group the run reads with.
    group: ConsumerGroupId,
    /// Where every partition without a `--from P:N` entry starts.
    base: Position,
    /// One `--from P:N` entry per named partition, on the run's one topic.
    entries: Vec<((GtsInstanceId, u32), Sequence)>,
}

/// What a run's end needs, from its start to its cleanup.
enum RunState {
    /// The prepare phase is running; a dropped prepare leaves its progress.
    Preparing(PrepareProgress),
    /// The consumer is running; a CLI end cancels it and joins it.
    Running {
        progress: PrepareProgress,
        cancel: CancellationToken,
        run: JoinHandle<Result<(), EventBrokerError>>,
    },
    /// The consumer's end was observed in the run loop; its handle resolved
    /// there and is never awaited again.
    Ended(PrepareProgress),
}

impl RunState {
    /// Ends the run within [`CLEANUP_BOUND`] in all: a running consumer is
    /// cancelled and joined (its result becomes the outcome), a create still
    /// in flight is awaited when `wait_for_create`, and the group is deleted
    /// and its journal file removed. Whatever the bound cuts is abandoned:
    /// the journal file stays, and the next run's sweep retries it.
    async fn finish(
        self,
        resolved: &ResolvedContext,
        log: &CallLog,
        end: &ConsumeEnd,
        wait_for_create: bool,
    ) -> RunOutcome {
        let (progress, run) = match self {
            Self::Preparing(progress) | Self::Ended(progress) => (progress, None),
            Self::Running {
                progress,
                cancel,
                run,
            } => {
                cancel.cancel();
                (progress, Some(run))
            }
        };
        let PrepareProgress {
            journal,
            journal_lock: _,
            group,
            mut creating,
        } = progress;
        let bounded = async {
            // The consumer's own result: a run the SDK ended by itself
            // carried it out of the loop; a CLI end cancelled the run above
            // and takes its result here.
            let outcome = match run {
                Some(mut run) => match (&mut run).await {
                    Ok(result) => RunOutcome::Finished(result),
                    Err(_) => RunOutcome::Panicked,
                },
                None => match end {
                    ConsumeEnd::RunEnded {
                        result: Ok(result), ..
                    } => RunOutcome::Finished(result.clone()),
                    ConsumeEnd::RunEnded { result: Err(_), .. } => RunOutcome::Panicked,
                    _ => RunOutcome::Finished(Ok(())),
                },
            };
            let group = match group {
                Some(group) => Some(group),
                None if wait_for_create => {
                    let answer = match creating.as_mut() {
                        Some(wait) => wait.await.ok(),
                        // No create was started.
                        None => None,
                    };
                    match answer {
                        Some(Ok(group)) => Some(group),
                        // The create failed or was lost: there is no group of
                        // this run's to delete.
                        Some(Err(_)) | None => None,
                    }
                }
                // A signal ends at once, without waiting for a create still
                // in flight: it stays behind, as a killed run's group does.
                None => None,
            };
            if let Some(group) = group {
                let answer = delete_group(resolved, log, &group).await;
                match after_delete(&answer) {
                    AfterDelete::Remove => {
                        if let Some(journal) = &journal {
                            journal.remove(&group);
                        }
                    }
                    AfterDelete::Keep => warn_kept(&group),
                }
            }
            outcome
        };
        match tokio::time::timeout(CLEANUP_BOUND, bounded).await {
            Ok(outcome) => outcome,
            Err(_elapsed) => {
                // The bound cut the cleanup: the group was not deleted, and
                // the journal file stays for the next run's sweep either way.
                if let Some(group) = group {
                    warn_kept(&group);
                }
                RunOutcome::Finished(Ok(()))
            }
        }
    }
}

/// What the prepare phase left for the run phase.
struct RunPhase {
    prepared: Prepared,
    progress: PrepareProgress,
    /// The `--idle-timeout` the run ends on, if any.
    idle: Option<Duration>,
    /// The instant the command started, which the idle clock is measured
    /// from.
    started: Instant,
    /// Whether a raced failure's warn renders the JSON error object: the
    /// same decision `main` makes for the failure lines.
    json_errors: bool,
}

/// Runs one `consume`: resolves the settings, races the prepare phase
/// against the signal stream and the idle deadline, then runs the consumer
/// until one of its ends. The prepare phase sweeps dead runs' journal
/// entries, resolves the topics of the `--type` selections, creates the
/// run's ephemeral consumer group and journals it. The run phase starts the
/// consumer with one in-memory offset store and prints every delivered
/// event as one JSON line, at most `--count` of them. On every end the
/// consumer is stopped, the group is deleted and its journal file removed,
/// bounded by [`CLEANUP_BOUND`] in all; a signal during the prepare phase
/// ends at once without waiting for a create still in flight.
///
/// # Errors
///
/// [`ConsumeEnd::PrepareFailed`] when a setting is missing or invalid, a
/// flag value is refused, or a broker call is refused or cannot be reached;
/// [`ConsumeEnd::Signal`] when a signal ends the run; [`ConsumeEnd::Idle`]
/// when nothing printed for the idle timeout; [`ConsumeEnd::Count`] when the
/// count was reached; [`ConsumeEnd::OutputClosed`] when the run's stdout
/// failed; [`ConsumeEnd::RunEnded`] when the consumer ended by itself.
pub async fn run(
    global: &GlobalArgs,
    args: &ConsumeArgs,
    env: Environment,
    signals: &mut Signals,
) -> Result<(), ConsumeEnd> {
    let now = Utc::now();
    args.validate(now)
        .map_err(|error| ConsumeEnd::PrepareFailed(error.into()))?;
    let idle = args
        .idle()
        .map_err(|error| ConsumeEnd::PrepareFailed(error.into()))?;
    // The idle clock starts at the command's start, so it bounds the prepare
    // phase too, not only the run.
    let started = Instant::now();
    // The raced failure's warn follows the effective output format, decided
    // the way `main` decides a failure line's shape: `-o json` when the flag
    // says so, else the stdout default (json on a pipe, table on a
    // terminal).
    let json_errors = match global.output {
        Some(OutputFormat::Json) => true,
        Some(OutputFormat::Table) => false,
        None => env.stdout() == StdoutKind::Pipe,
    };
    let data_dir = env.data_dir().map(std::path::Path::to_path_buf);
    let resolved = resolve(global, env).map_err(ConsumeEnd::PrepareFailed)?;
    let log = CallLog::new(global.debug, resolved.broker());
    let mut progress = PrepareProgress {
        journal: data_dir.map(|dir| EphemeralGroups::new(&dir, &journal_key(&resolved))),
        ..Default::default()
    };
    let prepared = tokio::select! {
        biased;
        signal = signals.recv() => Err(ConsumeEnd::Signal(signal)),
        () = sleep_until(started + idle.unwrap_or_default()), if idle.is_some() => {
            Err(ConsumeEnd::Idle { printed: 0, requested: args.count })
        }
        prepared = prepare(&resolved, &log, args, now, &mut progress) => {
            prepared.map_err(ConsumeEnd::PrepareFailed)
        }
    };
    match prepared {
        Ok(prepared) => {
            phase_two(
                &resolved,
                &log,
                args,
                RunPhase {
                    prepared,
                    progress,
                    idle,
                    started,
                    json_errors,
                },
                signals,
            )
            .await
        }
        Err(end) => {
            // A signal ends at once: the create still in flight stays behind,
            // as a killed run's group does. Any other end awaits it for the
            // rest of the cleanup bound.
            let wait_for_create = !matches!(end, ConsumeEnd::Signal(_));
            let state = RunState::Preparing(progress);
            state.finish(&resolved, &log, &end, wait_for_create).await;
            Err(end)
        }
    }
}

/// Resolves the settings from the flags, the environment and the config
/// file, clear-text policy included.
///
/// # Errors
///
/// [`CliError`] when a setting is missing or invalid.
fn resolve(global: &GlobalArgs, env: Environment) -> Result<ResolvedContext, CliError> {
    let flags = Flags {
        broker: global.broker.clone(),
        registry: global.registry.clone(),
        output: global.output,
        config: global.config.clone(),
        context: global.context.clone(),
    };
    Ok(ContextResolver::new(env).resolve(&flags)?)
}

/// The journal key of the run's context: the context's name, or the broker
/// and the identity subject for a run with none, so no context name is a raw
/// path component.
fn journal_key(resolved: &ResolvedContext) -> String {
    match resolved.context_name() {
        Some(name) => name.to_owned(),
        None => format!(
            "--broker {} {}",
            resolved.broker(),
            resolved.identity().subject()
        ),
    }
}

/// Everything the run phase needs: the journal sweep, the topics the run
/// reads, the group create and its journal entry, and the `--from`
/// positions. Holds no state past its own await, so being dropped leaves
/// only what `progress` keeps.
///
/// # Errors
///
/// [`CliError`] when a broker call is refused or cannot be reached.
async fn prepare(
    resolved: &ResolvedContext,
    log: &CallLog,
    args: &ConsumeArgs,
    now: DateTime<Utc>,
    progress: &mut PrepareProgress,
) -> Result<Prepared, CliError> {
    let broker = resolved.broker().connect()?;
    let ctx = resolved
        .identity()
        .security_context(resolved.credential().bearer())?;
    if let Some(journal) = &progress.journal {
        sweep(&broker, &ctx, log, journal).await;
    }
    let selection = interest_topics(&broker, &ctx, log, args).await?;
    let group = create_group(resolved, log, progress).await?;
    record_journal(progress, &group);
    let (base, entries) = positions(args, &selection.topics, now)?;
    Ok(Prepared {
        topics: selection.topics,
        typed: selection.typed,
        group,
        base,
        entries,
    })
}

/// Records the group in the journal, or warns once that this run's group is
/// not journaled: the run goes on, and a killed run then leaves its group
/// behind.
fn record_journal(progress: &mut PrepareProgress, group: &ConsumerGroupId) {
    match &progress.journal {
        Some(journal) => match journal.record(group) {
            Ok(lock) => progress.journal_lock = Some(lock),
            Err(error) => {
                StderrLine::new(&format_args!("{NOT_JOURNALED} ({error})")).write();
            }
        },
        // No data dir to write a journal to: the same residual as a creator
        // failure, and the same warning.
        None => StderrLine::new(&NOT_JOURNALED).write(),
    }
}

/// Deletes the groups of dead runs' journal entries, before this run's own
/// create. A failure here never ends the command: it warns and goes on.
async fn sweep(
    broker: &RestBroker,
    ctx: &SecurityContext,
    log: &CallLog,
    journal: &EphemeralGroups,
) {
    let report = match journal.sweep() {
        Ok(report) => report,
        Err(error) => {
            StderrLine::new(&format_args!("{SWEEP_SKIPPED} ({error})")).write();
            return;
        }
    };
    for group in &report.dead {
        let answer = log
            .call(
                "delete_consumer_group",
                broker.delete_consumer_group(ctx, group),
            )
            .await;
        match after_delete(&answer) {
            AfterDelete::Remove => journal.remove(group),
            AfterDelete::Keep => warn_kept(group),
        }
    }
}

/// What the type reads resolved: the topics the run reads and, per distinct
/// `--type`, the topic its filtered read named.
struct InterestTopics {
    /// Each `--topic` as given, then one entry per distinct `--type`: the
    /// run's topic list, in that order.
    topics: Vec<GtsInstanceId>,
    /// One pair per distinct `--type`, in order: its type id and the topic
    /// the type's filtered read named.
    typed: Vec<(GtsTypeId, GtsInstanceId)>,
}

/// The topics the run reads: each `--topic` as given, plus one filtered read
/// per distinct `--type`, whose first answer names the type's topic. The
/// mapping is kept: the run's JOIN interests group each type's pattern under
/// the topic its type resolved to.
///
/// # Errors
///
/// [`CliError::NotFound`] when a `--topic` value is no GTS instance id;
/// [`CliError::TypeUnresolved`] when a `--type` value is no GTS type id or
/// its filtered read answers an empty page; [`CliError::Broker`] when a read
/// is refused or cannot be reached.
async fn interest_topics(
    broker: &RestBroker,
    ctx: &SecurityContext,
    log: &CallLog,
    args: &ConsumeArgs,
) -> Result<InterestTopics, CliError> {
    let mut topics = Vec::new();
    for text in &args.topic {
        let topic = GtsInstanceId::try_new(text).map_err(|_| CliError::NotFound(text.clone()))?;
        topics.push(topic);
    }
    let mut typed = Vec::new();
    for text in distinct_event_types(args) {
        let type_id = GtsTypeId::try_new(text).map_err(|_| CliError::TypeUnresolved)?;
        let page = log
            .call(
                "list_event_types",
                broker.list_event_types(ctx, EventTypeQuery::new().id(type_id.clone())),
            )
            .await?;
        let Some(event_type) = page.items.first() else {
            return Err(CliError::TypeUnresolved);
        };
        typed.push((type_id, event_type.topic.clone()));
        topics.push(event_type.topic.clone());
    }
    Ok(InterestTopics { topics, typed })
}

/// The distinct `--type` values of the run, in order.
fn distinct_event_types(args: &ConsumeArgs) -> Vec<&String> {
    let mut distinct: Vec<&String> = Vec::new();
    for text in &args.event_type {
        if !distinct.contains(&text) {
            distinct.push(text);
        }
    }
    distinct
}

/// The `--type` selections as the patterns the consumer matches event types
/// with: a bare id matches exactly. The values parsed as type ids in the
/// prepare phase, so a pattern that no longer parses is a broken state, not
/// a flag refusal.
///
/// # Errors
///
/// [`CliError::Usage`] when a resolved type id no longer parses as a
/// pattern.
fn type_patterns(args: &ConsumeArgs) -> Result<Vec<GtsIdPattern>, CliError> {
    let mut patterns = Vec::new();
    for text in distinct_event_types(args) {
        let pattern = GtsIdPattern::try_new(text)
            .map_err(|_| CliError::Usage("a --type id no longer parses".to_owned()))?;
        patterns.push(pattern);
    }
    Ok(patterns)
}

/// The run's JOIN interests when `--type` selections resolve the topics: one
/// interest per distinct topic, in first-appearance order. An interest
/// carries only the patterns of the `--type` values that resolved to its
/// topic - topic-equality in an interest scopes pattern matching, so a
/// pattern whose type resolved to another topic never matched on this
/// topic's interest, and dropping it changes no observable behaviour. A
/// topic no type resolved to (a bare `--topic` value) has no patterns of its
/// own and keeps the whole flat list, today's exact semantics for that
/// interest - its >32 refusal is unchanged.
///
/// The interests carry the topic and its patterns only: the SDK's consumer
/// takes the ownership filter, the tenant and the barrier mode from the
/// consumer's own settings, which the run sets as before.
///
/// # Errors
///
/// [`CliError::Usage`] when a resolved type id no longer parses as a pattern -
/// the values parsed as type ids in the prepare phase, so that is a broken
/// state, not a flag refusal; [`CliError::Broker`] when an interest refuses
/// the SDK's build.
fn per_topic_interests(
    topics: &[GtsInstanceId],
    typed: &[(GtsTypeId, GtsInstanceId)],
) -> Result<Vec<SubscriptionInterest>, CliError> {
    let mut typed_patterns = Vec::new();
    for (type_id, topic) in typed {
        let pattern = GtsIdPattern::try_new(type_id.as_ref())
            .map_err(|_| CliError::Usage("a --type id no longer parses".to_owned()))?;
        typed_patterns.push((pattern, topic));
    }
    let mut interests = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for topic in topics {
        if seen.contains(&topic.as_ref()) {
            continue;
        }
        seen.push(topic.as_ref());
        let own: Vec<GtsIdPattern> = typed_patterns
            .iter()
            .filter(|(_, resolved)| resolved.as_ref() == topic.as_ref())
            .map(|(pattern, _)| pattern.clone())
            .collect();
        // A topic no type resolved to keeps the whole flat list.
        let selected = if own.is_empty() {
            typed_patterns
                .iter()
                .map(|(pattern, _)| pattern.clone())
                .collect()
        } else {
            own
        };
        let interest = SubscriptionInterest::builder()
            .topic(topic.clone())
            .types(selected)
            .build()
            .map_err(CliError::from)?;
        interests.push(interest);
    }
    Ok(interests)
}

/// One `--from P:N` entry per named partition, on the run's one topic.
type FromEntries = Vec<((GtsInstanceId, u32), Sequence)>;

/// The run's positions: the base every partition without a `--from P:N`
/// entry starts at, and one entry per `P:N` value, keyed on the run's one
/// topic. The values were refused already if malformed, so a parse failure
/// here is a usage error with the parser's own rule.
///
/// # Errors
///
/// [`CliError::Usage`] when a `--from` value no longer parses.
fn positions(
    args: &ConsumeArgs,
    topics: &[GtsInstanceId],
    now: DateTime<Utc>,
) -> Result<(Position, FromEntries), CliError> {
    let mut base = Position::Latest;
    let mut entries = Vec::new();
    for value in &args.from {
        match parse_position(value, now) {
            Ok(StartPosition::Earliest) => base = Position::Earliest,
            Ok(StartPosition::Latest) => base = Position::Latest,
            Ok(StartPosition::At(at)) => base = Position::At(at),
            Ok(StartPosition::Exact { partition, offset }) => {
                let topic = topics.first().ok_or_else(|| {
                    CliError::Usage("--from P:N needs exactly one topic in the run".to_owned())
                })?;
                entries.push(((topic.clone(), partition), Sequence::assigned(offset)));
            }
            Err(error) => return Err(CliError::Usage(error.to_string())),
        }
    }
    Ok((base, entries))
}

/// Creates the run's consumer group: the CLI creates it itself, rather than
/// an anonymous auto group, so it knows the id to delete. The create runs on
/// its own task, and its answer flows through `progress`, so a prepare
/// dropped mid-create leaves the answer to the cleanup.
///
/// # Errors
///
/// [`CliError::Broker`] when the create is refused or cannot be reached, or
/// when its task ended without an answer.
async fn create_group(
    resolved: &ResolvedContext,
    log: &CallLog,
    progress: &mut PrepareProgress,
) -> Result<ConsumerGroupId, CliError> {
    let (answer, wait) = oneshot::channel();
    let endpoint = resolved.broker().clone();
    let ctx = resolved
        .identity()
        .security_context(resolved.credential().bearer())?;
    let log = log.clone();
    tokio::spawn(async move {
        let created = match endpoint.connect() {
            Ok(broker) => {
                let request = CreateConsumerGroupRequest {
                    client_agent: client_agent(),
                    description: None,
                };
                log.call(
                    "create_consumer_group",
                    broker.create_consumer_group(&ctx, request),
                )
                .await
            }
            Err(error) => Err(BrokerFailure::from(error)),
        };
        // A receiver that went away (the run ended without waiting) leaves a
        // group the broker may have created: nothing was journaled, so no
        // sweep can find it.
        let _unused = answer.send(created.map(|group| group.id));
    });
    progress.creating = Some(wait);
    let created = match progress.created().await {
        Some(created) => created,
        // The create was started just above, so its answer only fails to
        // arrive when its task ended without one; either way this run has no
        // group id to journal, and it ends as a refused create.
        None => Err(BrokerFailure::from(EventBrokerError::Internal(
            "the group create ended without an answer".to_owned(),
        ))),
    };
    let group = created.map_err(CliError::Broker)?;
    progress.group = Some(group);
    Ok(group)
}

/// The run phase: starts the consumer with the prepare phase's values, then
/// races its ends. Every delivered event prints as one compact flushed JSON
/// line, at most `--count` of them. The biased order keeps a signal ahead of
/// everything, a reached count ahead of a failure in the same poll, and the
/// run's own end ahead of the idle deadline. On every end the consumer is
/// cancelled (unless it ended by itself), joined and cleaned up within the
/// cleanup bound, and a failure that raced the CLI's end is warned once.
///
/// # Errors
///
/// The [`ConsumeEnd`] the run ended with, its cleanup already done.
async fn phase_two(
    resolved: &ResolvedContext,
    log: &CallLog,
    args: &ConsumeArgs,
    phase: RunPhase,
    signals: &mut Signals,
) -> Result<(), ConsumeEnd> {
    let RunPhase {
        prepared,
        progress,
        idle,
        started,
        json_errors,
    } = phase;
    let Prepared {
        topics,
        typed,
        group,
        base,
        entries,
    } = prepared;
    let broker = resolved
        .broker()
        .connect()
        .map_err(|error| ConsumeEnd::PrepareFailed(error.into()))?;
    let ctx = resolved
        .identity()
        .security_context(resolved.credential().bearer())
        .map_err(|error| ConsumeEnd::PrepareFailed(error.into()))?;
    let (printed_tx, printed_rx) = watch::channel(0u64);
    let (closed_tx, mut closed_rx) = oneshot::channel();
    let handler = PrintHandler::new(
        tokio::io::stdout(),
        match args.count {
            Some(count) => PrintLimit::UpTo(count),
            None => PrintLimit::All,
        },
        printed_tx,
        closed_tx,
    );
    let mut builder = ConsumerBuilder::new(Arc::new(broker)).group(ConsumerGroupRef::id(group));
    if typed.is_empty() {
        // No `--type` selection: the topics as given, no patterns, so every
        // interest matches every event type on its topic.
        builder = builder
            .topics(topics)
            .event_type_patterns(type_patterns(args).map_err(ConsumeEnd::PrepareFailed)?);
    } else {
        builder = builder.subscription_interests(
            per_topic_interests(&topics, &typed).map_err(ConsumeEnd::PrepareFailed)?,
        );
    }
    let mut builder = builder
        .client_agent(client_agent())
        .ownership_filter(
            args.scope
                .unwrap_or(ConsumeScope::Tenant)
                .ownership_filter(),
        )
        .buffering(consumer_buffering())
        .security_context(ctx);
    if let Some(tenant) = args.tenant {
        builder = builder.subject_tenant(tenant);
    }
    // The offset manager changes the builder's state, so it is set last, and
    // the handler after it.
    let ready = builder
        .offset_manager(RunOffsets::new(base, entries))
        .handler(handler);
    let cancel = CancellationToken::new();
    let mut run = tokio::spawn(ready.run_blocking(cancel.clone()));
    let mut count_rx = printed_rx.clone();
    let mut idle_rx = printed_rx;
    let mut count_live = args.count.is_some();
    let mut output_live = true;
    let mut idle_live = true;
    let mut last_print = started;
    let threshold = args.count.unwrap_or(u64::MAX);
    // What the run's cause text reads, in case the SDK ends it: the token's
    // expiry from the resolved identity, the credential's kind.
    let cause = cause_context(resolved, Utc::now());
    let end = loop {
        tokio::select! {
            biased;
            signal = signals.recv() => break ConsumeEnd::Signal(signal),
            reached = count_rx.wait_for(|printed| *printed >= threshold), if count_live => {
                match reached {
                    Ok(_) => break ConsumeEnd::Count,
                    // The handler is gone: the run is ending, and the run
                    // arm decides.
                    Err(_) => count_live = false,
                }
            }
            closed = &mut closed_rx, if output_live => match closed {
                Ok(kind) => break ConsumeEnd::OutputClosed(kind),
                // The handler is gone without a write failure.
                Err(_) => output_live = false,
            },
            joined = &mut run => break ConsumeEnd::RunEnded {
                result: joined,
                cause,
            },
            printed = idle_rx.changed(), if idle_live => {
                match printed {
                    Ok(()) => last_print = Instant::now(),
                    // The handler is gone: wait for the run's own end.
                    Err(_) => idle_live = false,
                }
            }
            () = sleep_until(last_print + idle.unwrap_or_default()), if idle.is_some() && idle_live => {
                break ConsumeEnd::Idle {
                    printed: *idle_rx.borrow_and_update(),
                    requested: args.count,
                }
            }
        }
    };
    let state = match &end {
        // The consumer ended by itself: its handle resolved in the loop and
        // is never awaited again.
        ConsumeEnd::RunEnded { .. } => RunState::Ended(progress),
        _ => RunState::Running {
            progress,
            cancel,
            run,
        },
    };
    let outcome = state.finish(resolved, log, &end, true).await;
    let (_exit, warn) = reconcile(&end, &outcome, cause);
    if let Some(error) = warn {
        if json_errors {
            StderrLine::bare(&error.error_object()).write();
        } else {
            StderrLine::new(&error).write();
        }
    }
    Err(end)
}

/// Deletes `group`, mapping a failure to build the call to a broker failure
/// so one keep-or-remove rule covers every answer.
///
/// # Errors
///
/// [`BrokerFailure`] when the client cannot be built, the security context
/// cannot be built, or the delete is refused or cannot be reached.
async fn delete_group(
    resolved: &ResolvedContext,
    log: &CallLog,
    group: &ConsumerGroupId,
) -> Result<(), BrokerFailure> {
    let broker = resolved.broker().connect()?;
    let ctx = resolved
        .identity()
        .security_context(resolved.credential().bearer())
        .map_err(|_| {
            BrokerFailure::from(EventBrokerError::Internal(
                "cannot build the security context for the delete".to_owned(),
            ))
        })?;
    log.call(
        "delete_consumer_group",
        broker.delete_consumer_group(&ctx, group),
    )
    .await
}

/// The line a kept journal file leaves on stderr: it names the group, so the
/// next run's sweep can be traced to it. A cleanup the bound cut leaves the
/// same line: the group was not deleted either way.
fn warn_kept(group: &ConsumerGroupId) {
    StderrLine::new(&format_args!(
        "cannot delete the group {}; {KEPT}",
        group.as_uuid()
    ))
    .write();
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;

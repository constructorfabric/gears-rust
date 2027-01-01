//! Consumer groups: JOIN, SEEK to latest, stream, and stop. The stop decision
//! is [`StopRule`]; the async [`run`] loop only feeds it.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use event_broker_sdk::api::SubscriptionInterest;
use event_broker_sdk::rest::{RestBroker, StreamTransport};
use event_broker_sdk::{
    ControlCode, CreateConsumerGroupRequest, EventBrokerApi, EventBrokerError, GtsIdPattern,
    JoinRequest, OwnershipFilter, Position, SeekPosition, WireFrame,
};
use futures_util::StreamExt;
use serde::{Serialize, Serializer};
use tokio::sync::watch;
use toolkit_security::SecurityContext;

use crate::clock::{now_unix_ns, sleep_until_unix_ns};
use crate::error::LoadgenError;
use crate::phase::PhaseSpec;
use crate::report::ConsumerReport;
use crate::tally::{ConsumerTally, TallyScope};
use crate::tokens::{TokenError, TokenManager, context_for};

/// How long the loop waits for a frame before it checks the stop rule and
/// shutdown again; it bounds how late a quiet or deadline stop can come.
const TICK: Duration = Duration::from_millis(100);

const NANOS_PER_MILLI: u64 = 1_000_000;

/// Why a consumer stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// No event frame for the quiet period after the phase end.
    Quiet,
    /// The drain deadline passed first.
    Deadline,
    /// The broker sent a terminal control frame with this reason.
    Terminal(String),
    /// The stream, or a call setting it up, failed with this message.
    StreamError(String),
    /// The stream ended without a terminal frame: the client gave up
    /// reconnecting.
    StreamClosed,
    /// The process was asked to stop (SIGINT or SIGTERM).
    Interrupted,
}

impl Ended {
    /// Whether the consumer stopped because delivery went quiet.
    #[must_use]
    pub fn drained(&self) -> bool {
        matches!(self, Self::Quiet)
    }
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quiet => f.write_str("quiet"),
            Self::Deadline => f.write_str("deadline"),
            Self::Terminal(reason) => write!(f, "terminal: {reason}"),
            Self::StreamError(message) => write!(f, "stream_error: {message}"),
            Self::StreamClosed => f.write_str("stream_closed"),
            Self::Interrupted => f.write_str("interrupted"),
        }
    }
}

impl Serialize for Ended {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// What one wait on the stream produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    /// An event frame.
    Event,
    /// A heartbeat, topology or progress frame.
    Other,
    /// A terminal control frame, with its reason (empty when it gave none).
    Terminal(String),
    /// The stream yielded an error.
    StreamError(String),
    /// The stream ended.
    Closed,
    /// No frame within one tick.
    Idle,
}

impl Observation {
    /// Classifies a frame the stream yielded.
    #[must_use]
    pub fn frame(frame: &WireFrame) -> Self {
        match frame {
            WireFrame::Event(_) => Self::Event,
            WireFrame::Control {
                code: ControlCode::Terminal,
                reason,
                ..
            } => Self::Terminal(reason.clone().unwrap_or_default()),
            WireFrame::Heartbeat { .. }
            | WireFrame::Topology { .. }
            | WireFrame::Control { .. } => Self::Other,
        }
    }

    /// Classifies an error the stream yielded.
    #[must_use]
    pub fn error(err: &EventBrokerError) -> Self {
        Self::StreamError(err.to_string())
    }
}

/// The stop rule: stop on a terminal frame, a stream error or the stream's
/// end; at the drain deadline; or once no event frame has arrived for the
/// quiet period, counted from the later of the last event and the phase end.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_field_names,
    reason = "every time is in Unix nanoseconds, spelled as the phase file spells it"
)]
pub struct StopRule {
    end_at_unix_ns: u64,
    drain_deadline_unix_ns: u64,
    quiet_period_ns: u64,
    last_event_unix_ns: u64,
}

impl StopRule {
    /// A rule for a phase ending at `end_at_unix_ns`; times are Unix
    /// nanoseconds.
    #[must_use]
    pub fn new(end_at_unix_ns: u64, drain_deadline_unix_ns: u64, quiet_period_ns: u64) -> Self {
        Self {
            end_at_unix_ns,
            drain_deadline_unix_ns,
            quiet_period_ns,
            last_event_unix_ns: 0,
        }
    }

    /// Takes one observation made at `now_unix_ns`; `Some` means stop.
    pub fn observe(&mut self, observation: &Observation, now_unix_ns: u64) -> Option<Ended> {
        match observation {
            Observation::Terminal(reason) => return Some(Ended::Terminal(reason.clone())),
            Observation::StreamError(message) => return Some(Ended::StreamError(message.clone())),
            Observation::Closed => return Some(Ended::StreamClosed),
            Observation::Event => self.last_event_unix_ns = now_unix_ns,
            Observation::Other | Observation::Idle => {}
        }
        if now_unix_ns >= self.drain_deadline_unix_ns {
            return Some(Ended::Deadline);
        }
        let quiet_since = self.last_event_unix_ns.max(self.end_at_unix_ns);
        if now_unix_ns >= quiet_since.saturating_add(self.quiet_period_ns) {
            return Some(Ended::Quiet);
        }
        None
    }
}

/// One JOIN interest per consumer topic in an `only_mine` phase, otherwise one per
/// (consumer topic, tenant), each listing the topic's event types: the broker matches
/// an interest's tenant exactly.
///
/// # Errors
///
/// [`LoadgenError::Invalid`] when the phase has no consumers block, and
/// [`LoadgenError::Client`] when the SDK refuses an interest (more than 32
/// event types on a topic). [`LoadgenError::Invalid`] also covers an event
/// type id that parsed as a `GtsTypeId` but not as a pattern, which only a
/// broken internal invariant produces.
pub fn interests(spec: &PhaseSpec) -> Result<Vec<SubscriptionInterest>, LoadgenError> {
    let consumers = spec
        .consumers
        .as_ref()
        .ok_or_else(|| LoadgenError::Invalid("the phase has no consumers".to_owned()))?;
    let mut interests = Vec::new();
    for &topic_index in &consumers.topics {
        let topic = spec.topic(topic_index);
        let mut types = Vec::with_capacity(topic.event_types.len());
        for event_type in &topic.event_types {
            let pattern = GtsIdPattern::try_new(event_type.id.as_ref())
                .map_err(|err| LoadgenError::Invalid(err.to_string()))?;
            types.push(pattern);
        }
        if consumers.ownership == "only_mine" {
            interests.push(
                SubscriptionInterest::builder()
                    .topic(topic.id.clone())
                    .ownership_filter(OwnershipFilter::OnlyMine)
                    .types(types)
                    .build()?,
            );
            continue;
        }
        for &tenant in &spec.tenants {
            interests.push(
                SubscriptionInterest::builder()
                    .topic(topic.id.clone())
                    .subject_tenant(tenant)
                    .ownership_filter(OwnershipFilter::EntireTenant)
                    .types(types.clone())
                    .build()?,
            );
        }
    }
    Ok(interests)
}

/// The `client_agent` of group `group`: `eb-perf-loadgen/<run_id> (ph<i>/g<g>)`, an RFC
/// 9110 product followed by a comment.
#[must_use]
pub fn client_agent(spec: &PhaseSpec, group: u32) -> String {
    format!(
        "eb-perf-loadgen/{} (ph{}/g{group})",
        spec.run_id, spec.phase.index
    )
}

/// The tally scope of a checked phase.
#[must_use]
pub fn tally_scope(spec: &PhaseSpec) -> TallyScope {
    let topic_of_type: HashMap<_, _> = spec
        .topics
        .iter()
        .flat_map(|topic| {
            topic
                .event_types
                .iter()
                .map(|event_type| (event_type.id.clone(), topic.id.clone()))
        })
        .collect();
    TallyScope {
        run_id: spec.run_id,
        phase_index: spec.phase.index,
        topic_of_type,
        partition_key: spec.partition_key,
    }
}

/// What the setup calls and the leave produced, for the report.
#[derive(Debug, Default)]
struct Session {
    group_id: Option<String>,
    subscription: Option<event_broker_sdk::SubscriptionId>,
    assigned: Vec<(String, u32)>,
    leave_error: Option<String>,
}

/// Runs consumer group `group` until the stop rule or `shutdown` ends it, then
/// leaves (best effort) and returns its report.
pub async fn run(
    spec: Arc<PhaseSpec>,
    group: u32,
    mut shutdown: watch::Receiver<bool>,
    manager: Arc<TokenManager>,
) -> ConsumerReport {
    let mut tally = ConsumerTally::new(tally_scope(&spec));
    let mut session = Session::default();
    let ended = if sleep_until_unix_ns(spec.consumers_start_at_unix_ns, &mut shutdown).await {
        match group_context(&manager, &spec, group).await {
            Err(err) => {
                session.leave_error = Some(err.to_string());
                Ended::StreamError(err.to_string())
            }
            Ok(ctx) => match RestBroker::new(spec.broker_url.clone()) {
                Ok(broker) => {
                    let broker = broker.with_stream_transport(StreamTransport::Multipart);
                    let ended = consume(
                        &spec,
                        group,
                        &broker,
                        &ctx,
                        &mut session,
                        &mut tally,
                        &mut shutdown,
                    )
                    .await;
                    if let Some(id) = session.subscription {
                        session.leave_error = broker
                            .leave(&ctx, id)
                            .await
                            .err()
                            .map(|err| err.to_string());
                    }
                    ended
                }
                Err(err) => Ended::StreamError(format!("client: {err}")),
            },
        }
    } else {
        Ended::Interrupted
    };
    report(group, session, &tally, ended)
}

/// Builds the bearer context of the group: the user it mirrors in an `only_mine`
/// phase, the worker of the first tenant otherwise.
///
/// # Errors
///
/// [`TokenError::NoTenant`] when the spec names no tenant, and the errors of
/// [`TokenManager::worker`] and [`TokenManager::user_context`].
pub(crate) async fn group_context(
    manager: &TokenManager,
    spec: &PhaseSpec,
    group: u32,
) -> Result<SecurityContext, TokenError> {
    let consumers = spec
        .consumers
        .as_ref()
        .ok_or_else(|| TokenError::Config("the phase has no consumers".to_owned()))?;
    if consumers.ownership == "only_mine" {
        let producers = spec
            .producers
            .as_ref()
            .map_or(0, |producers| producers.count);
        let binding = manager.group_user(group, producers)?;
        let (context, _subject) = manager
            .user_context(binding.tenant, &binding.username)
            .await?;
        return Ok(context);
    }
    let tenant = spec.tenants.first().copied().ok_or(TokenError::NoTenant)?;
    context_for(manager, tenant).await
}

fn report(group: u32, session: Session, tally: &ConsumerTally, ended: Ended) -> ConsumerReport {
    ConsumerReport {
        group,
        group_id: session.group_id,
        subscription_id: session.subscription.map(|id| id.to_string()),
        assigned: session.assigned,
        tally: tally.report(),
        drained: ended.drained(),
        ended,
        leave_error: session.leave_error,
    }
}

async fn consume(
    spec: &PhaseSpec,
    group: u32,
    broker: &RestBroker,
    ctx: &SecurityContext,
    session: &mut Session,
    tally: &mut ConsumerTally,
    shutdown: &mut watch::Receiver<bool>,
) -> Ended {
    let setup_failed =
        |step: &str, err: &dyn fmt::Display| Ended::StreamError(format!("{step}: {err}"));
    let agent = client_agent(spec, group);
    let created = match broker
        .create_consumer_group(
            ctx,
            CreateConsumerGroupRequest {
                client_agent: agent.clone(),
                description: None,
            },
        )
        .await
    {
        Ok(created) => created,
        Err(err) => return setup_failed("create_consumer_group", &err),
    };
    session.group_id = Some(created.id.to_gts());
    let interests = match interests(spec) {
        Ok(interests) => interests,
        Err(err) => return setup_failed("join", &err),
    };
    let assignment = match broker
        .join(
            ctx,
            JoinRequest {
                consumer_group: created.id,
                client_agent: agent,
                interests,
                session_timeout: None,
            },
        )
        .await
    {
        Ok(assignment) => assignment,
        Err(err) => return setup_failed("join", &err),
    };
    session.subscription = Some(assignment.id);
    session.assigned = assignment
        .assigned
        .iter()
        .map(|p| (p.topic.to_string(), p.partition))
        .collect();
    let positions: Vec<SeekPosition> = assignment
        .assigned
        .iter()
        .map(|p| SeekPosition {
            topic: p.topic.clone(),
            partition: p.partition,
            value: Position::Latest,
        })
        .collect();
    if !positions.is_empty()
        && let Err(err) = broker
            .seek(ctx, assignment.id, assignment.topology_version, &positions)
            .await
    {
        return setup_failed("seek", &err);
    }
    let mut stream = match broker.stream(ctx, assignment.id).await {
        Ok(stream) => stream,
        Err(err) => return setup_failed("stream", &err),
    };
    let mut rule = StopRule::new(
        spec.end_at_unix_ns,
        spec.drain_deadline_unix_ns,
        spec.quiet_period_ms.saturating_mul(NANOS_PER_MILLI),
    );
    loop {
        if *shutdown.borrow() {
            return Ended::Interrupted;
        }
        let observation = match tokio::time::timeout(TICK, stream.next()).await {
            Err(_) => Observation::Idle,
            Ok(Some(Ok(frame))) => {
                if let WireFrame::Event(event) = &frame {
                    tally.observe(event, now_unix_ns());
                }
                Observation::frame(&frame)
            }
            Ok(Some(Err(err))) => Observation::error(&err),
            Ok(None) => Observation::Closed,
        };
        if let Some(ended) = rule.observe(&observation, now_unix_ns()) {
            return ended;
        }
    }
}

#[cfg(test)]
#[path = "consumer_tests.rs"]
mod tests;

//! Producers: event building, seq handling and outcome recording in
//! [`ProducerCore`], driven by the async [`run`] loop.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use event_broker_sdk::rest::RestBroker;
use event_broker_sdk::{
    Ack, EventBrokerApi, EventBrokerError, EventV1, GtsInstanceId, GtsTypeId, IngestOutcome,
};
use tokio::sync::watch;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::clock::{now_unix_ns, sleep_until_unix_ns};
use crate::error::LoadgenError;
use crate::phase::{PhaseSpec, RateKind, SOURCE};
use crate::report::ProducerReport;
use crate::shapes::{ShapeGenerator, WeightedPicker};
use crate::tally::{IntervalSet, ProducerLabel, SubjectTally};
use crate::tokens::{TokenError, TokenManager, context_for};

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The times every event of one request carries.
#[derive(Debug, Clone)]
pub struct RequestStamp {
    /// Where the events' end-to-end latency starts, as their subjects carry it.
    pub sent_at_unix_ns: u64,
    pub occurred_at: DateTime<Utc>,
}

/// How a request ended.
#[derive(Debug)]
pub enum RequestResult {
    /// The client returned.
    Completed(Result<IngestOutcome, EventBrokerError>),
    /// `request_timeout_ms` passed first.
    TimedOut,
}

/// One producer's state: the seqs it has handed out and what became of them.
#[derive(Debug)]
pub struct ProducerCore {
    run_id: Uuid,
    label: ProducerLabel,
    topic: GtsInstanceId,
    keys: Vec<Uuid>,
    types: Vec<(GtsTypeId, ShapeGenerator)>,
    picker: WeightedPicker,
    producer: u32,
    producers: u32,
    identity: String,
    subject_type: GtsTypeId,
    batch_size: u64,
    /// The first seq of the next request. Advances once a request's outcome is
    /// accepted or unknown; a rejected request's seqs go out again.
    next_seq: u64,
    requests: u64,
    sent_events: u64,
    acked: IntervalSet,
    unknown: IntervalSet,
    errors: BTreeMap<String, u64>,
    late_sends: u64,
    max_lag_ns: u64,
    first_send_unix_ns: Option<u64>,
    last_ack_unix_ns: Option<u64>,
}

impl ProducerCore {
    /// Producer `producer` of a checked phase.
    ///
    /// # Errors
    ///
    /// [`LoadgenError::Invalid`] when the phase has no producers block. Every
    /// other failure would be a broken internal invariant, since
    /// [`PhaseSpec::from_json`] already refused it.
    pub fn new(spec: &PhaseSpec, producer: u32) -> Result<Self, LoadgenError> {
        let producers = spec
            .producers
            .as_ref()
            .ok_or_else(|| LoadgenError::Invalid("the phase has no producers".to_owned()))?;
        let producer_index = usize::try_from(producer).unwrap_or(usize::MAX);
        let topic_index = producers.topics[producer_index.rem_euclid(producers.topics.len())];
        let topic = spec.topic(topic_index);
        let tenants = spec.tenants.len();
        let keys_eff = usize::try_from(producers.keys.get())
            .unwrap_or(usize::MAX)
            .min(tenants);
        let keys = (0..keys_eff)
            .map(|j| spec.tenants[(producer_index.rem_euclid(tenants) + j).rem_euclid(tenants)])
            .collect();
        let mut types = Vec::with_capacity(topic.event_types.len());
        for (type_index, event_type) in topic.event_types.iter().enumerate() {
            let generator = event_type
                .generator(&format!("topics[{topic_index}].event_types[{type_index}]"))?;
            types.push((event_type.id.clone(), generator));
        }
        Ok(Self {
            run_id: spec.run_id,
            label: ProducerLabel::for_producer(spec.phase.index, producer),
            topic: topic.id.clone(),
            keys,
            types,
            picker: WeightedPicker::new(topic.event_types.iter().map(|t| t.weight).collect()),
            producer,
            producers: producers.count,
            identity: producers.identity.clone(),
            subject_type: producers.subject_type.clone(),
            batch_size: u64::from(producers.batch_size.get()),
            next_seq: 1,
            requests: 0,
            sent_events: 0,
            acked: IntervalSet::default(),
            unknown: IntervalSet::default(),
            errors: BTreeMap::new(),
            late_sends: 0,
            max_lag_ns: 0,
            first_send_unix_ns: None,
            last_ack_unix_ns: None,
        })
    }

    /// The producer index and count of a `user_scoped` phase; `None` otherwise.
    #[must_use]
    pub fn user_slot(&self) -> Option<(u32, u32)> {
        (self.identity == "user_scoped").then_some((self.producer, self.producers))
    }

    /// The producer's label, `ph<i>p<p>`.
    #[must_use]
    pub fn label(&self) -> &ProducerLabel {
        &self.label
    }

    /// The topic the producer publishes to.
    #[must_use]
    pub fn topic(&self) -> &GtsInstanceId {
        &self.topic
    }

    /// The tenant of the event with seq `seq` (1-based): the producer's keys in
    /// turn, one per batch. A batch is published with one worker token, which
    /// covers one tenant.
    #[must_use]
    pub fn key_for_seq(&self, seq: u64) -> Uuid {
        let keys = u64::try_from(self.keys.len()).unwrap_or(u64::MAX);
        let batch = seq.saturating_sub(1).div_euclid(self.batch_size);
        let index = batch.rem_euclid(keys);
        self.keys[usize::try_from(index).unwrap_or(0)]
    }

    /// The seqs the next request carries.
    #[must_use]
    pub fn pending_seqs(&self) -> RangeInclusive<u64> {
        self.next_seq..=self.next_seq + self.batch_size - 1
    }

    /// The events of the next request, one per pending seq, each with a fresh
    /// id from `next_id`.
    ///
    /// # Panics
    ///
    /// Never in practice: the phase checker already fixed every envelope value
    /// [`EventV1::build`] checks, so the `expect` is unreachable. A future SDK
    /// check the phase does not mirror fails here loudly instead of minting a
    /// metrics series.
    #[expect(
        clippy::expect_used,
        reason = "the phase expects an envelope the phase checker already admitted"
    )]
    pub fn build_request(
        &mut self,
        stamp: &RequestStamp,
        next_id: &mut dyn FnMut() -> Uuid,
        owner: Option<(Uuid, Uuid)>,
    ) -> Vec<EventV1> {
        let mut events = Vec::new();
        for seq in self.pending_seqs() {
            let (type_id, generator) = &self.types[self.picker.pick()];
            let (tenant, subject_owner) = match owner {
                Some((tenant, subject)) => (tenant, Some(subject)),
                None => (self.key_for_seq(seq), None),
            };
            let mut builder = EventV1::builder_for(type_id.clone(), generator.value())
                .id(next_id())
                .subject_tenant(tenant)
                .source(SOURCE)
                .subject(
                    SubjectTally {
                        run_id: self.run_id,
                        label: self.label.clone(),
                        seq,
                        sent_at_ns: stamp.sent_at_unix_ns,
                    }
                    .to_string(),
                )
                .subject_type_of(self.subject_type.clone())
                .occurred_at(stamp.occurred_at);
            if let Some(subject) = subject_owner {
                builder = builder.subject_owner(subject);
            }
            events.push(
                builder.build().expect(
                    "the phase checker admitted every envelope value EventV1::build checks",
                ),
            );
        }
        events
    }

    /// Counts a request going out at `sent_unix_ns`.
    pub fn record_send(&mut self, sent_unix_ns: u64) {
        self.requests += 1;
        self.sent_events += self.batch_size;
        self.first_send_unix_ns.get_or_insert(sent_unix_ns);
    }

    /// Counts an open-loop request that went out `lag_ns` after its slot.
    pub fn record_late(&mut self, lag_ns: u64) {
        self.late_sends += 1;
        self.max_lag_ns = self.max_lag_ns.max(lag_ns);
    }

    /// Records how the pending request ended, at `at_unix_ns`.
    ///
    /// Accepted: its seqs are acked. A transport error or a timeout: the broker
    /// may or may not hold the events, so the seqs are unknown. Either way the
    /// seqs advance. Any other error is a rejection: the next request reuses
    /// the seqs, so seqs stay gap-free among accepted events.
    pub fn record(&mut self, result: RequestResult, at_unix_ns: u64) {
        match result {
            RequestResult::Completed(Ok(_)) => {
                for seq in self.pending_seqs() {
                    self.acked.insert(seq);
                }
                self.last_ack_unix_ns = Some(at_unix_ns);
                self.next_seq += self.batch_size;
            }
            RequestResult::Completed(Err(EventBrokerError::Transport(_))) => {
                self.count_error("Transport");
                self.mark_unknown();
            }
            RequestResult::TimedOut => {
                self.count_error("timeout");
                self.mark_unknown();
            }
            RequestResult::Completed(Err(rejection)) => {
                self.count_error(rejection.kind());
            }
        }
    }

    fn mark_unknown(&mut self) {
        for seq in self.pending_seqs() {
            self.unknown.insert(seq);
        }
        self.next_seq += self.batch_size;
    }

    fn count_error(&mut self, label: &str) {
        *self.errors.entry(label.to_owned()).or_default() += 1;
    }

    /// The producer's numbers so far.
    #[must_use]
    pub fn report(&self) -> ProducerReport {
        ProducerReport {
            label: self.label.to_string(),
            topic: self.topic.to_string(),
            keys: self.keys.clone(),
            requests: self.requests,
            sent_events: self.sent_events,
            acked: self.acked.clone(),
            unknown: self.unknown.clone(),
            errors: self.errors.clone(),
            late_sends: self.late_sends,
            max_lag_ns: self.max_lag_ns,
            first_send_unix_ns: self.first_send_unix_ns,
            last_ack_unix_ns: self.last_ack_unix_ns,
        }
    }
}

/// The per-producer gap between open-loop requests: `batch_size * count /
/// events_per_second` seconds, in nanoseconds.
#[must_use]
pub fn open_interval_ns(batch_size: u32, count: u32, events_per_second: u64) -> u64 {
    let events = u128::from(batch_size) * u128::from(count) * NANOS_PER_SECOND;
    let interval = events
        .checked_div(u128::from(events_per_second))
        .unwrap_or(u128::MAX);
    u64::try_from(interval).unwrap_or(u64::MAX)
}

/// An open-loop schedule: request `k` is due at `start + k * interval`, and
/// nothing goes out at or after `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "every time is in Unix nanoseconds, spelled as the phase file spells it"
)]
pub struct OpenLoopSchedule {
    pub start_unix_ns: u64,
    pub end_unix_ns: u64,
    pub interval_ns: u64,
}

/// What to do about request `k`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The phase is over.
    Done,
    /// Wait until the slot, then send.
    WaitUntil(u64),
    /// The slot has passed: send at once.
    Late { lag_ns: u64 },
}

impl OpenLoopSchedule {
    /// The slot of request `k`, seen at `now_unix_ns`. Each slot is computed
    /// from the start, so a late request does not push the later ones back. A
    /// slot due before `end` but seen at or after it is [`Slot::Done`].
    #[must_use]
    pub fn slot(&self, k: u64, now_unix_ns: u64) -> Slot {
        if now_unix_ns >= self.end_unix_ns {
            return Slot::Done;
        }
        let Some(due) = k
            .checked_mul(self.interval_ns)
            .and_then(|offset| offset.checked_add(self.start_unix_ns))
        else {
            return Slot::Done;
        };
        if due >= self.end_unix_ns {
            return Slot::Done;
        }
        if now_unix_ns > due {
            return Slot::Late {
                lag_ns: now_unix_ns - due,
            };
        }
        Slot::WaitUntil(due)
    }

    /// Whether a request may still go out at `now_unix_ns`: only before
    /// `end`. A wake for a slot due just before `end` can land after it, since
    /// a timer fires on the next millisecond tick.
    #[must_use]
    pub fn may_send(&self, now_unix_ns: u64) -> bool {
        now_unix_ns < self.end_unix_ns
    }
}

/// How a producer task paces its requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// Back to back from `start` while the clock is before `end`.
    Closed {
        start_unix_ns: u64,
        end_unix_ns: u64,
    },
    Open(OpenLoopSchedule),
}

impl Pacing {
    /// The pacing a checked phase asks for.
    #[must_use]
    pub fn for_phase(spec: &PhaseSpec) -> Self {
        let open = spec.producers.as_ref().and_then(|producers| {
            let events_per_second = producers.rate.events_per_second?;
            (producers.rate.kind == RateKind::Open).then(|| OpenLoopSchedule {
                start_unix_ns: spec.start_at_unix_ns,
                end_unix_ns: spec.end_at_unix_ns,
                interval_ns: open_interval_ns(
                    producers.batch_size.get(),
                    producers.count,
                    events_per_second.get(),
                ),
            })
        });
        match open {
            Some(schedule) => Self::Open(schedule),
            None => Self::Closed {
                start_unix_ns: spec.start_at_unix_ns,
                end_unix_ns: spec.end_at_unix_ns,
            },
        }
    }
}

/// Where the end-to-end latency of a request's events starts.
#[derive(Debug, Clone, Copy)]
enum LatencyStart {
    /// The due time of the request's open-loop slot, so the time a request
    /// waits behind a slow one counts.
    Slot(u64),
    /// The real send time: a closed loop has no schedule.
    Send,
}

impl LatencyStart {
    /// The start of a request really sent at `sent_unix_ns`.
    fn unix_ns(self, sent_unix_ns: u64) -> u64 {
        match self {
            Self::Slot(due_unix_ns) => due_unix_ns,
            Self::Send => sent_unix_ns,
        }
    }
}

/// Builds the worker-bearer context of the tenant the batch is for.
///
/// # Errors
///
/// [`TokenError::NoTenant`] when the batch is empty, and the errors of
/// [`TokenManager::worker`].
pub(crate) async fn batch_context(
    manager: &TokenManager,
    events: &[EventV1],
) -> Result<SecurityContext, TokenError> {
    let tenant = events
        .first()
        .map(EventV1::subject_tenant)
        .ok_or(TokenError::NoTenant)?;
    context_for(manager, tenant).await
}

/// Runs one producer until its pacing ends or `shutdown` turns true, one
/// request in flight, and returns its report. A request in flight when
/// `shutdown` turns true still runs to its outcome (at most the request
/// timeout), so no seq is left unrecorded.
pub async fn run(
    mut core: ProducerCore,
    broker: RestBroker,
    pacing: Pacing,
    request_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
    manager: Arc<TokenManager>,
) -> ProducerReport {
    let mut k: u64 = 0;
    if let Pacing::Closed { start_unix_ns, .. } = pacing
        && !sleep_until_unix_ns(start_unix_ns, &mut shutdown).await
    {
        return core.report();
    }
    loop {
        if *shutdown.borrow() {
            break;
        }
        let latency_start = match pacing {
            Pacing::Closed { end_unix_ns, .. } => {
                if now_unix_ns() >= end_unix_ns {
                    break;
                }
                LatencyStart::Send
            }
            Pacing::Open(schedule) => {
                let now = now_unix_ns();
                match schedule.slot(k, now) {
                    Slot::Done => break,
                    Slot::WaitUntil(due) => {
                        if !sleep_until_unix_ns(due, &mut shutdown).await
                            || !schedule.may_send(now_unix_ns())
                        {
                            break;
                        }
                        LatencyStart::Slot(due)
                    }
                    Slot::Late { lag_ns } => {
                        core.record_late(lag_ns);
                        LatencyStart::Slot(now - lag_ns)
                    }
                }
            }
        };
        k += 1;
        send_one(&mut core, &broker, &manager, request_timeout, latency_start).await;
    }
    core.report()
}

async fn send_one(
    core: &mut ProducerCore,
    broker: &RestBroker,
    manager: &TokenManager,
    request_timeout: Duration,
    latency_start: LatencyStart,
) {
    let sent_at = now_unix_ns();
    let latency_start_ns = latency_start.unix_ns(sent_at);
    let (events, ctx) = match core.user_slot() {
        None => {
            let events = core.build_request(
                &RequestStamp {
                    sent_at_unix_ns: latency_start_ns,
                    occurred_at: Utc::now(),
                },
                &mut Uuid::new_v4,
                None,
            );
            let ctx = match batch_context(manager, &events).await {
                Ok(ctx) => ctx,
                Err(err) => {
                    core.record(
                        RequestResult::Completed(Err(EventBrokerError::Unauthorized {
                            detail: err.to_string(),
                        })),
                        now_unix_ns(),
                    );
                    return;
                }
            };
            (events, ctx)
        }
        Some((producer, producers)) => {
            let binding = match manager.producer_user(producer, producers) {
                Ok(binding) => binding,
                Err(err) => {
                    core.record(
                        RequestResult::Completed(Err(EventBrokerError::Unauthorized {
                            detail: err.to_string(),
                        })),
                        now_unix_ns(),
                    );
                    return;
                }
            };
            match manager
                .user_context(binding.tenant, &binding.username)
                .await
            {
                Ok((ctx, subject)) => {
                    let events = core.build_request(
                        &RequestStamp {
                            sent_at_unix_ns: latency_start_ns,
                            occurred_at: Utc::now(),
                        },
                        &mut Uuid::new_v4,
                        Some((binding.tenant, subject)),
                    );
                    (events, ctx)
                }
                Err(err) => {
                    core.record(
                        RequestResult::Completed(Err(EventBrokerError::Unauthorized {
                            detail: err.to_string(),
                        })),
                        now_unix_ns(),
                    );
                    return;
                }
            }
        }
    };
    core.record_send(sent_at);
    let outcome = match events.as_slice() {
        [event] => {
            tokio::time::timeout(request_timeout, broker.publish(&ctx, event, Ack::Accepted)).await
        }
        batch => {
            tokio::time::timeout(
                request_timeout,
                broker.publish_batch(&ctx, batch, Ack::Accepted),
            )
            .await
        }
    };
    let result = match outcome {
        Ok(completed) => RequestResult::Completed(completed),
        Err(_) => RequestResult::TimedOut,
    };
    core.record(result, now_unix_ns());
}

#[cfg(test)]
#[path = "producer_tests.rs"]
mod tests;

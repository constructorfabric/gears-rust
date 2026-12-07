//! A broker for the feed's tests: it answers the calls a feed's open and
//! close make from a script, and records every call it gets.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use event_broker_sdk::models::EventType;
use event_broker_sdk::{
    Ack, ConsumerGroup, ConsumerGroupId, ConsumerGroupKind, ConsumerGroupQuery,
    CreateConsumerGroupRequest, EventBrokerApi, EventBrokerError, EventV1, FrameStream,
    IngestOutcome, JoinRequest, Page, PartitionRange, ProducerCursors, ProducerId, ProducerMode,
    ResetScope, SeekPosition, SeekResult, Subscription, SubscriptionAssignment, SubscriptionId,
    Topic, TopicSegment,
};
use sea_orm::sea_query::prelude::DateTime;
use tokio::sync::Notify;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// The `created_at` of every group the fake creates; the feed never reads it.
const CREATED_AT: &str = "2026-12-03T10:00:00Z";

/// One call the fake got, `owner` being the caller's subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// `create_consumer_group`, with the request's description.
    CreateGroup {
        owner: Uuid,
        description: Option<String>,
    },
    /// `list_event_types`.
    ListEventTypes { owner: Uuid },
    /// `delete_consumer_group` of `group`.
    DeleteGroup { owner: Uuid, group: ConsumerGroupId },
    /// Any other call; the fake answers it with an error.
    Unscripted { method: &'static str },
}

/// Answers each broker call of a feed from its script, recording the call.
///
/// Each `create_consumer_group` takes the next scripted answer;
/// `list_event_types` always fails, so a consumer's start stops at its first
/// broker call; `delete_consumer_group` wakes [`FakeBroker::deletes`] and
/// succeeds, except for the group [`FakeBroker::failing_delete_of`] names.
/// Every other call fails as `Unscripted`.
#[derive(Debug)]
pub struct FakeBroker {
    creates: Mutex<VecDeque<Result<ConsumerGroupId, EventBrokerError>>>,
    calls: Mutex<Vec<Call>>,
    deleted: Notify,
    failing_delete: Option<ConsumerGroupId>,
}

impl FakeBroker {
    /// The text of the error `list_event_types` answers.
    pub const LIST_REFUSED: &'static str = "the event types cannot be listed";

    /// The text of the error the delete of [`Self::failing_delete_of`]'s
    /// group answers.
    pub const DELETE_REFUSED: &'static str = "the consumer group cannot be deleted";

    /// A fake whose `create_consumer_group` calls answer `creates`, in order.
    pub fn new(
        creates: impl IntoIterator<Item = Result<ConsumerGroupId, EventBrokerError>>,
    ) -> Self {
        Self {
            creates: Mutex::new(creates.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
            deleted: Notify::new(),
            failing_delete: None,
        }
    }

    /// The same fake, whose delete of `group` is recorded and wakes
    /// [`Self::deletes`] as any other, then fails with
    /// [`Self::DELETE_REFUSED`].
    pub fn failing_delete_of(self, group: ConsumerGroupId) -> Self {
        Self {
            failing_delete: Some(group),
            ..self
        }
    }

    /// Every call so far, in the order the fake got them.
    pub fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits until the fake has got `count` deletes, then returns every
    /// call so far. Unbounded: the caller bounds it.
    pub async fn deletes(&self, count: usize) -> Vec<Call> {
        loop {
            let calls = self.calls();
            let deletes = calls
                .iter()
                .filter(|call| matches!(call, Call::DeleteGroup { .. }))
                .count();
            if deletes >= count {
                return calls;
            }
            // `notify_one` keeps a permit when no one waits yet, so a delete
            // recorded after the read above is not missed.
            self.deleted.notified().await;
        }
    }

    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    /// Records `method` as an unscripted call and answers its error.
    fn unscripted(&self, method: &'static str) -> EventBrokerError {
        self.record(Call::Unscripted { method });
        EventBrokerError::Internal(format!("the fake broker has no answer for {method}"))
    }
}

#[async_trait]
impl EventBrokerApi for FakeBroker {
    async fn register_producer(
        &self,
        _: &SecurityContext,
        _: ProducerMode,
        _: &str,
    ) -> Result<ProducerId, EventBrokerError> {
        Err(self.unscripted("register_producer"))
    }

    async fn publish(
        &self,
        _: &SecurityContext,
        _: &EventV1,
        _: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        Err(self.unscripted("publish"))
    }

    async fn publish_batch(
        &self,
        _: &SecurityContext,
        _: &[EventV1],
        _: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        Err(self.unscripted("publish_batch"))
    }

    async fn get_producer_cursors(
        &self,
        _: &SecurityContext,
        _: ProducerId,
    ) -> Result<ProducerCursors, EventBrokerError> {
        Err(self.unscripted("get_producer_cursors"))
    }

    async fn reset_producer_chain(
        &self,
        _: &SecurityContext,
        _: ProducerId,
        _: ResetScope<'_>,
    ) -> Result<(), EventBrokerError> {
        Err(self.unscripted("reset_producer_chain"))
    }

    async fn create_consumer_group(
        &self,
        ctx: &SecurityContext,
        req: CreateConsumerGroupRequest,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        self.record(Call::CreateGroup {
            owner: ctx.subject_id(),
            description: req.description.clone(),
        });
        let answer = self
            .creates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        let Some(answer) = answer else {
            return Err(EventBrokerError::Internal(
                "the fake broker has no answer left for create_consumer_group".to_owned(),
            ));
        };
        let created_at = DateTime::parse_from_rfc3339(CREATED_AT)
            .unwrap_or_else(|error| panic!("parse {CREATED_AT}: {error}"))
            .to_utc();
        answer.map(|id| ConsumerGroup {
            id,
            tenant: ctx.subject_tenant_id(),
            owner_principal: ctx.subject_id(),
            kind: ConsumerGroupKind::Anonymous,
            description: req.description,
            created_at,
        })
    }

    async fn get_consumer_group(
        &self,
        _: &SecurityContext,
        _: &ConsumerGroupId,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        Err(self.unscripted("get_consumer_group"))
    }

    async fn list_consumer_groups(
        &self,
        _: &SecurityContext,
        _: ConsumerGroupQuery,
    ) -> Result<Page<ConsumerGroup>, EventBrokerError> {
        Err(self.unscripted("list_consumer_groups"))
    }

    async fn delete_consumer_group(
        &self,
        ctx: &SecurityContext,
        id: &ConsumerGroupId,
    ) -> Result<(), EventBrokerError> {
        self.record(Call::DeleteGroup {
            owner: ctx.subject_id(),
            group: *id,
        });
        self.deleted.notify_one();
        if self.failing_delete == Some(*id) {
            return Err(EventBrokerError::Internal(Self::DELETE_REFUSED.to_owned()));
        }
        Ok(())
    }

    async fn join(
        &self,
        _: &SecurityContext,
        _: JoinRequest,
    ) -> Result<SubscriptionAssignment, EventBrokerError> {
        Err(self.unscripted("join"))
    }

    async fn get_subscription(
        &self,
        _: &SecurityContext,
        _: SubscriptionId,
    ) -> Result<Subscription, EventBrokerError> {
        Err(self.unscripted("get_subscription"))
    }

    async fn list_subscriptions(
        &self,
        _: &SecurityContext,
    ) -> Result<Vec<Subscription>, EventBrokerError> {
        Err(self.unscripted("list_subscriptions"))
    }

    async fn leave(&self, _: &SecurityContext, _: SubscriptionId) -> Result<(), EventBrokerError> {
        Err(self.unscripted("leave"))
    }

    async fn stream(
        &self,
        _: &SecurityContext,
        _: SubscriptionId,
    ) -> Result<FrameStream, EventBrokerError> {
        Err(self.unscripted("stream"))
    }

    async fn seek(
        &self,
        _: &SecurityContext,
        _: SubscriptionId,
        _: i64,
        _: &[SeekPosition],
    ) -> Result<Vec<SeekResult>, EventBrokerError> {
        Err(self.unscripted("seek"))
    }

    async fn list_topics(&self, _: &SecurityContext) -> Result<Vec<Topic>, EventBrokerError> {
        Err(self.unscripted("list_topics"))
    }

    async fn list_topic_segments(
        &self,
        _: &SecurityContext,
        _: &str,
        _: u32,
        _: PartitionRange,
    ) -> Result<TopicSegment, EventBrokerError> {
        Err(self.unscripted("list_topic_segments"))
    }

    async fn list_event_types(
        &self,
        ctx: &SecurityContext,
    ) -> Result<Vec<EventType>, EventBrokerError> {
        self.record(Call::ListEventTypes {
            owner: ctx.subject_id(),
        });
        Err(EventBrokerError::Internal(Self::LIST_REFUSED.to_owned()))
    }

    async fn get_event_type(
        &self,
        _: &SecurityContext,
        _: &str,
    ) -> Result<EventType, EventBrokerError> {
        Err(self.unscripted("get_event_type"))
    }
}

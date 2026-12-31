//! The domain events on the Event Broker: the Change Publisher binding that
//! puts each [`ValueEvent`] on the settings events topic, and the envelope it
//! is built as.
//!
//! Best-effort, and never on the path of the change: [`BrokerChangePublisher`]
//! stamps the event, puts it on a bounded queue and returns, so the request,
//! the reconcile pass or the secret resolution that raised it does not wait
//! for the broker. One background task, [`DomainEventDelivery`], takes the
//! queue in order and publishes each event under the gear's publishing
//! identity, each bounded by `publish_timeout_seconds`; a refusal or a timeout
//! is logged at `warn` and the event is lost, and the change stands. An event
//! raised while the queue is full is dropped, logged at `warn`, and one whose
//! key cannot be the envelope's `subject` is refused before the queue. An
//! event raised before the root tenant is known — a declaration registered at
//! init — waits in the queue for it; one taken while the hub holds no broker
//! is only logged.
//! The topic and the event types ride the gear's manifest
//! (`crate::gts::broker`). The audit trail stays the authoritative record.
//!
//! The envelope: `subject` is the setting key and `subject_type` the setting
//! declaration type; `subject_tenant` is the tenant of a value or secret event,
//! and the root tenant for a declaration event, since a declaration is
//! platform-wide. No body carries a value (`settings_service_sdk::events`),
//! and a value event names its actor only when the actor acted from the
//! event's own tenant.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use event_broker_sdk::{EventBrokerError, EventV1, GtsTypeId, validate};
use serde::Serialize;
use settings_service_sdk::gts::{
    DECLARATION_REACTIVATED_EVENT_TYPE, DECLARATION_REGISTERED_EVENT_TYPE,
    DECLARATION_RETIRED_EVENT_TYPE, DECLARATION_SCHEMA, DECLARATION_UPDATED_EVENT_TYPE,
    SECRET_USED_EVENT_TYPE, VALUE_CHANGE_FAILED_EVENT_TYPE, VALUE_CHANGED_EVENT_TYPE,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::domain::coherence::BroadcastSink;
use crate::domain::ports::{ChangePublisher, ValueEvent};
use crate::infra::broadcast::EVENT_SOURCE;
use crate::infra::event_broker::EventBrokerClient;
use crate::infra::event_schemas::{
    DeclarationChanged, SecretUsed, ValueChangeFailed, ValueChanged,
};
use crate::infra::write_metrics::LoggingPublisher;

/// The event type of `event`, the key it is about, and the tenant it is
/// published under (`None`: the root tenant).
fn routing(event: &ValueEvent) -> (&'static str, &str, Option<Uuid>) {
    match event {
        ValueEvent::Changed { key, tenant_id, .. } => {
            (VALUE_CHANGED_EVENT_TYPE, key, Some(*tenant_id))
        }
        ValueEvent::ChangeFailed { key, tenant_id, .. } => {
            (VALUE_CHANGE_FAILED_EVENT_TYPE, key, Some(*tenant_id))
        }
        ValueEvent::DeclarationRegistered { key, .. } => {
            (DECLARATION_REGISTERED_EVENT_TYPE, key, None)
        }
        ValueEvent::DeclarationUpdated { key, .. } => (DECLARATION_UPDATED_EVENT_TYPE, key, None),
        ValueEvent::DeclarationRetired { key, .. } => (DECLARATION_RETIRED_EVENT_TYPE, key, None),
        ValueEvent::DeclarationReactivated { key, .. } => {
            (DECLARATION_REACTIVATED_EVENT_TYPE, key, None)
        }
        ValueEvent::SecretUsed { key, tenant_id, .. } => {
            (SECRET_USED_EVENT_TYPE, key, Some(*tenant_id))
        }
    }
}

/// The actor as an event under `tenant_id` may name it: only an actor of
/// that tenant, and `actor_withheld` otherwise.
///
/// The upward disclosure boundary, at the event: the weakest reader of a
/// tenant's events is one entitled to that tenant alone, and to it an actor
/// who acted from another tenant — an ancestor's administrator writing below
/// — is not shown, as the history of that tenant does not show it. The audit
/// trail holds the actor; `change_set_id` leads a reader entitled to it there.
fn shown_actor(actor: String, actor_tenant: Uuid, tenant_id: Uuid) -> (Option<String>, bool) {
    if actor_tenant == tenant_id {
        (Some(actor), false)
    } else {
        (None, true)
    }
}

/// The body of `event`, as its event type's schema registers it.
fn body(event: &ValueEvent) -> Result<serde_json::Value, serde_json::Error> {
    fn json(body: impl Serialize) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(body)
    }
    match event.clone() {
        ValueEvent::Changed {
            key,
            tenant_id,
            actor,
            actor_tenant,
            change_set_id,
        } => {
            let (actor, actor_withheld) = shown_actor(actor, actor_tenant, tenant_id);
            json(ValueChanged {
                key,
                tenant: tenant_id.to_string(),
                actor,
                actor_withheld,
                change_set_id,
            })
        }
        ValueEvent::ChangeFailed {
            key,
            tenant_id,
            actor,
            actor_tenant,
            reason,
            change_set_id,
        } => {
            let (actor, actor_withheld) = shown_actor(actor, actor_tenant, tenant_id);
            json(ValueChangeFailed {
                key,
                tenant: tenant_id.to_string(),
                actor,
                actor_withheld,
                reason,
                change_set_id,
            })
        }
        ValueEvent::DeclarationRegistered { key, actor }
        | ValueEvent::DeclarationUpdated { key, actor }
        | ValueEvent::DeclarationRetired { key, actor }
        | ValueEvent::DeclarationReactivated { key, actor } => {
            json(DeclarationChanged { key, actor })
        }
        ValueEvent::SecretUsed {
            key,
            tenant_id,
            resolving_service,
            request_id,
        } => json(SecretUsed {
            key,
            tenant: tenant_id.to_string(),
            resolving_service,
            request_id,
        }),
    }
}

/// The broker event of `event`, which occurred at `occurred_at`. The builder
/// fixes the event's id (a fresh UUID v7).
///
/// # Errors
/// The broker SDK's, when a member is out of its bounds — a key longer than a
/// `subject` may be.
pub fn build_domain_event(
    event: &ValueEvent,
    root: Uuid,
    occurred_at: DateTime<Utc>,
) -> Result<EventV1, EventBrokerError> {
    let (type_id, key, tenant) = routing(event);
    let event_type = GtsTypeId::new(type_id);
    match body(event) {
        Ok(data) => EventV1::builder_for(event_type, data),
        Err(_) => EventV1::builder_without_data(event_type),
    }
    .subject_tenant(tenant.unwrap_or(root))
    .source(EVENT_SOURCE)
    .subject(key)
    .subject_type_of(GtsTypeId::new(DECLARATION_SCHEMA))
    .occurred_at(occurred_at)
    .build()
}

/// How many events may wait for the broker. A burst past it — the broker
/// slower than the changes for this long, or the root tenant unknown for this
/// many events — loses its newest events, the queue never growing: an event is
/// a few hundred bytes, so the bound is one of staleness, not of memory. Not
/// configurable.
pub const QUEUE_CAPACITY: usize = 1024;

/// How long the delivery task keeps publishing what is queued once the gear
/// stops, so the events of the last changes are not lost to every restart.
/// With one publish in flight at the stop it stays inside the gear's bound for
/// its background tasks at the longest `publish_timeout_seconds`.
pub const STOP_DRAIN: Duration = Duration::from_secs(2);

/// An event waiting for the delivery task, with the time it was raised at.
struct Raised {
    event: ValueEvent,
    occurred_at: DateTime<Utc>,
}

/// The Change Publisher bound to the Event Broker: the queueing half. See the
/// module documentation.
pub struct BrokerChangePublisher {
    queue: mpsc::Sender<Raised>,
}

impl BrokerChangePublisher {
    /// A publisher over the gear's broker client, and the delivery task that
    /// empties its queue. Resolves nothing; nothing is published until the
    /// task runs.
    #[must_use]
    pub fn new(client: Arc<EventBrokerClient>) -> (Self, DomainEventDelivery) {
        Self::with_capacity(client, QUEUE_CAPACITY)
    }

    /// [`Self::new`] with a queue of `capacity` events.
    #[must_use]
    pub fn with_capacity(
        client: Arc<EventBrokerClient>,
        capacity: usize,
    ) -> (Self, DomainEventDelivery) {
        let (queue, queued) = mpsc::channel(capacity);
        (Self { queue }, DomainEventDelivery { client, queued })
    }
}

#[async_trait]
impl ChangePublisher for BrokerChangePublisher {
    /// Log the event, stamp it and queue it. Never waits, and needs neither
    /// the broker nor the root tenant: an event raised before the gear serves
    /// — a declaration registered at init — waits in the queue for the
    /// delivery task. `occurred_at` is fixed here, so it is the time of the
    /// change, not of the delivery. A full queue drops the event.
    ///
    /// An event whose key cannot be the envelope's `subject` is refused here,
    /// by the broker's own rule: it could never be published, and queued it
    /// would hold a place an event that can be published needs.
    async fn publish(&self, event: ValueEvent) {
        LoggingPublisher::log(&event);
        let (name, key, _) = routing(&event);
        if let Err(error) = validate::subject(key) {
            warn!(
                event = name,
                %key,
                %error,
                "domain event not published: its key cannot be the subject"
            );
            return;
        }
        let raised = Raised {
            event,
            occurred_at: Utc::now(),
        };
        match self.queue.try_send(raised) {
            Ok(()) => {}
            Err(TrySendError::Full(raised)) => {
                let (event, key, _) = routing(&raised.event);
                warn!(event, %key, "domain event dropped: the publish queue is full");
            }
            Err(TrySendError::Closed(raised)) => {
                let (event, key, _) = routing(&raised.event);
                debug!(event, %key, "domain event not published: delivery stopped");
            }
        }
    }
}

/// The delivering half of the Change Publisher: the one task that publishes
/// the queued events, in the order they were raised. See the module
/// documentation.
pub struct DomainEventDelivery {
    client: Arc<EventBrokerClient>,
    queued: mpsc::Receiver<Raised>,
}

impl DomainEventDelivery {
    /// Publish the queue until `cancel` fires, then what is still queued for
    /// at most [`STOP_DRAIN`]; the rest is dropped, counted in one `warn`.
    ///
    /// An event taken while the hub holds no broker is dropped. With a broker,
    /// the event waits until the root tenant is known — the envelope of a
    /// declaration event and the publishing identity both name it — and the
    /// queue holds what is raised meanwhile.
    ///
    /// Each publish is bounded by `publish_timeout_seconds` on its own and
    /// neither feeds nor obeys the request path's failure memory: a broker
    /// that fails the domain events does not mute the cache broadcasts.
    pub async fn run(mut self, cancel: CancellationToken) {
        info!("domain event delivery started");
        let mut in_hand = None;
        while let Some(raised) = self.next(&cancel).await {
            if self.client.broker().is_none() {
                Self::no_broker(&raised);
                continue;
            }
            let Some(root) = self.root(&cancel).await else {
                in_hand = Some(raised);
                break;
            };
            self.deliver(raised, root).await;
        }
        self.drain(in_hand).await;
        info!("domain event delivery stopped");
    }

    /// The next queued event; `None` once `cancel` fired, or every publisher
    /// is gone and nothing more can be queued.
    async fn next(&mut self, cancel: &CancellationToken) -> Option<Raised> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            next = self.queued.recv() => next,
        }
    }

    /// The root tenant, once known; `None` when `cancel` fired first.
    async fn root(&self, cancel: &CancellationToken) -> Option<Uuid> {
        tokio::select! {
            biased;
            root = self.client.root_known() => Some(root),
            () = cancel.cancelled() => None,
        }
    }

    /// The stop: publish `in_hand` — the event the stop found waiting for the
    /// root tenant — and what is queued, for at most [`STOP_DRAIN`]. Nothing
    /// waits for the root tenant here: while it is unknown, the rest is left.
    async fn drain(&mut self, in_hand: Option<Raised>) {
        let until = Instant::now() + STOP_DRAIN;
        let mut next = in_hand.or_else(|| self.queued.try_recv().ok());
        while let Some(raised) = next {
            let published = match self.client.root_tenant() {
                Some(root) => tokio::time::timeout_at(until, self.deliver(raised, root))
                    .await
                    .is_ok(),
                None => false,
            };
            if !published {
                // The event cut here counts with the ones still queued.
                let left = self.queued.len() + 1;
                warn!(left, "domain events left unpublished at the stop");
                return;
            }
            next = self.queued.try_recv().ok();
        }
    }

    fn no_broker(raised: &Raised) {
        let (event, key, _) = routing(&raised.event);
        debug!(event, %key, "domain event not published: no broker");
    }

    async fn deliver(&self, raised: Raised, root: Uuid) {
        let (event, key, _) = routing(&raised.event);
        let built = match build_domain_event(&raised.event, root, raised.occurred_at) {
            Ok(built) => built,
            Err(error) => {
                warn!(event, %key, %error, "domain event not built");
                return;
            }
        };
        let Some(session) = self.client.background_session() else {
            Self::no_broker(&raised);
            return;
        };
        if let Err(error) = session.publish(built).await {
            warn!(event, %key, %error, "domain event not published");
        }
    }
}

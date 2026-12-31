# cf-gears-event-broker-sdk

High-level Rust SDK for the `event-broker` gear.

Wire concerns (JSON serialisation, producer-chain bookkeeping,
subscription lifecycle recovery, canonical error handling) are handled inside the
SDK. Callers work with their own typed event structs, a single `EventBrokerApi` trait,
and structured producer and consumer builders.

## GTS event declarations

`gts::EventV1<P>` is the abstract event base. An owning gear declares its
event type with `#[toolkit_gts::gts_type_schema(base = EventV1, ..)]`:

```rust
use event_broker_sdk::gts::{EventV1, EventV1Traits};
use toolkit_gts::{gts_id, gts_type_schema};

#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~example.shop.orders.placed.v1~"),
    description = "An order was placed",
    properties = "order_id",
    traits = EventV1Traits::builder()
        .with_topic(gts_id!("cf.core.events.topic.v1~example.shop._.orders.v1"))
        .with_allowed_subject_types([gts_id!("example.shop.orders.order.v1~")])
        .build(),
)]
pub struct OrderPlacedV1 {
    pub order_id: uuid::Uuid,
}
```

The macro registers the derived schema in the GTS inventory. Its fields
define `data`, which is required for a payload-bearing event; a unit struct
with `properties = ""` leaves `data` optional. `EventV1Traits` also defines the
base's trait schema, so Rust checks trait field names and types.
`EventV1Traits::builder()` requires both `.with_topic(...)` and
`.with_allowed_subject_types(...)`, in either order. Only then is `.build()`
available; omitting either required method is a compile error. An explicitly
empty subject-type list rejects every subject type at publish time. The partition
pointer defaults to `"/subject_tenant"`; use `.with_partition_key("/data/order_id")` at
any point before `.build()` to override it. Setters accept borrowed strings or
owned `String` values; subject types can be any iterator of strings. Values are
written explicitly into the derived schema. Omitting a trait from `x-gts-traits`
instead inherits its value from the GTS chain or its schema default. Declare the
topic separately as an instance of `gts::TopicV1`.

Use `EventV1::<()>::TYPE_ID` to refer to the base type. A derived struct is also
the payload type `P` of its events; [Events](#events) shows how to build one.

## Error model

The SDK traits and wrappers use domain-readable local errors in-process:
`EventBrokerApi` returns `EventBrokerError`, `backend::Backend` returns
`BackendError` (feature 0007), and producer/consumer wrappers return `EventBrokerError`
for local typed validation, retry, and dispatch. Those errors are canonical-error
compatible: before errors cross an API or transport boundary they convert to the
canonical categories and RFC 9457 `Problem` representation from
`toolkit-canonical-errors`.

`Problem.instance` and `Problem.trace_id` are boundary-owned fields. SDK domain
errors do not treat them as business data; HTTP or RPC middleware attaches them
when converting a `CanonicalError` into the final problem response.

## Design source

Sourced from `modules/system/event-broker/docs/DESIGN.md` on the `event-broker-design`
branch.

```
DESIGN_PIN = bb8e169ee04eb40bdda18ff3a01da980c86fa546
```

---

## Events

An event is an `EventV1<P>`, generic over its payload type `P`; `EventV1` alone is
`EventV1<serde_json::Value>`, the untyped form. A gear declares each event type as a
derived type schema under `EventV1` (see
[GTS event declarations](#gts-event-declarations)) and names the event with a type
alias. An event's `subject_type` is any GTS type id the producer chooses, typically its own
domain type such as `gts.acme.shop.orders.order.v1~`: the broker declares no subject type and
only checks the id against the event type's `allowed_subject_types`.

```rust
use event_broker_sdk::gts::EventV1Traits;
use event_broker_sdk::{EventV1, GtsTypeId, gts_id};
use toolkit_gts::gts_type_schema;

#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~acme.shop.orders.created.v1~"),
    description = "An order was created",
    properties = "order_id,total_cents",
    traits = EventV1Traits::builder()
        .with_topic(gts_id!("cf.core.events.topic.v1~acme.shop.orders.events.v1"))
        .with_allowed_subject_types([gts_id!("acme.shop.orders.order.v1~")])
        .build(),
)]
pub struct OrderCreatedV1 {
    pub order_id: Uuid,
    pub total_cents: i64,
}
pub type OrderCreated = EventV1<OrderCreatedV1>;

let event = OrderCreated::builder(OrderCreatedV1 { order_id, total_cents: 4299 })
    .subject_tenant(tenant_id)
    .subject(order_id.to_string())
    .subject_type_of(GtsTypeId::new(gts_id!("acme.shop.orders.order.v1~")))
    .subject_owner(customer_id) // optional
    .build()?;
```

`build()` checks the envelope fields and returns an `EventBrokerError` naming the first one
that is missing or invalid. The event's `type` comes from the payload type. `id` defaults to a
new UUID v7 and `occurred_at` to the current time, both fixed when `build()` runs; set them
with `.id(..)` and `.occurred_at(..)`. `.source(..)` and `.trace_parent(..)` are optional; a
producer stamps its own `source` and refuses an event that already has one.
`.subject_owner(..)` is optional too: it addresses the event to one principal of its tenant,
and without it the event is tenant-wide.
`.subject_type::<S>()` takes the type id of `S`, any GTS type declared in Rust;
`.subject_type_of(..)` takes the id itself. `EventV1::builder_for(type_id, data)` and `EventV1::builder_without_data(type_id)`
build untyped events. A payload declared with `#[gts_type_schema]` carries every field: an
unset `Option` field travels as `null` (see `EventPayload` for the schema attribute that says
so).

For a new gear, name the payload struct after the event and the major version of its type
id, `<Name>V<major>`, and the alias for the full event `<Name>`: `pub struct OrderCreatedV1 { .. }`
with `pub type OrderCreated = EventV1<OrderCreatedV1>;`. `#[gts_type_schema]` refuses a struct
whose version suffix does not match its type id. This is a recommendation for new gears
only: existing gears keep the names they have.

`OrderCreated::EVENT_TYPE_ID` is the event's type id. With `gts::GtsSchema` in scope,
`OrderCreated::TYPE_ID` also compiles, but it is the base type's id
(`gts.cf.core.events.event.v1~`), from `EventV1`'s own `GtsSchema` impl.

## Producer quick-start

### DB-free direct producer

```rust
use std::sync::Arc;

use event_broker_sdk::{Ack, DirectProducer, EventBrokerApi};

// Obtain from ClientHub.
let broker = hub.get::<dyn EventBrokerApi>()?;

let producer = DirectProducer::builder()
    .broker(Arc::clone(&broker))
    .security_context(ctx.clone())
    .source("order-service")
    .topics(["gts.cf.core.events.topic.v1~acme.shop.orders.events.v1"])
    .event_type_patterns(["gts.cf.core.events.event.v1~acme.shop.orders.*"])
    .build()
    .await?;

// `event` is the `OrderCreated` built in the Events section above.
producer.publish(event, Ack::Accepted).await?;
```

`build()` registers a fresh producer id with the broker; the producer stamps its `source`
and chain numbers on every event, so the event itself carries neither. `Ack::Persisted {
within }` asks for the stored answer: `Persisted` once the backend stores the event,
`Accepted` when the wait ends first (the event stays admitted), `Duplicate` for a resend.
The broker caps the wait by its `publish.max_wait_secs`; `RestBroker` sends `within` as
`Prefer: wait=N` in whole seconds rounded up, at most its `with_sync_wait` (30 s by
default), and sizes its request timeout 5 s above that.

A `DirectProducer` registers a fresh producer id when it is built and keeps its chain head
in memory, so deduplication is always on. It serializes its publishes per topic. At most
`max_waiting_per_topic` publishes (default 64) wait on one topic; the next fails at once
with `ProducerBusy`. After a publish whose outcome it does not see (an error or a dropped
future), re-publishing the same event (same `id`) before any other publish on that topic
resends it with the numbers it carried, so the broker answers `Duplicate` if the first
attempt was stored; any other publish on that topic re-reads the producer's head first. A
`SequenceViolation` answer means the numbers were stale: the next publish, the same event
included, re-reads the head. The producer does not retry by itself, and a re-publish after a
restart is not deduplicated.

Not covered: if an earlier request of another event, whose outcome was not seen, commits the
numbers an event was last sent with, re-publishing that event is answered `Duplicate`
although it was not stored. The broker deduplicates on the numbers, not on the event id
(#5660). Also not covered, in chained mode: a re-publish whose earlier attempt was stored is
answered `SequenceViolation` when an earlier unseen request reaches the broker later and
moves the head past it; the next publish then stores it again.

### DB-aware managed outbox producer (`outbox` feature)

```rust
use event_broker_sdk::{OutboxRegistration, OutboxSetup, ProducerMode, producer_registration_migrations};
use toolkit_db::outbox::{Outbox, Partitions};

// Run explicitly during service migration, before building the OutboxSetup.
toolkit_db::migration_runner::run_migrations_for_gear(
    &db,
    "event-broker-producer",
    producer_registration_migrations(),
)
.await?;

let setup = OutboxSetup::builder()
    .broker(Arc::clone(&broker))
    .db(db.clone())
    .security_context(ctx.clone())
    .source("order-service")
    .client_agent("order-service/1.0")
    .registration(OutboxRegistration::managed(ProducerMode::Chained, "orders.created"))
    .topics(["gts.cf.core.events.topic.v1~acme.shop.orders.events.v1"])
    .event_type_patterns(["gts.cf.core.events.event.v1~acme.shop.orders.*"])
    .queue("event-broker-producer", Partitions::of(16))
    .build()
    .await?;
let handle = setup.start(Outbox::builder(db.clone())).await?;
let producer = handle.producer().clone();

// in_transaction fires the returned wake only if the transaction commits, so
// nothing is published for a rolled-back write.
toolkit_db::outbox::in_transaction(&db, |txn| Box::pin(async move {
    write_business_state(txn).await?;
    // `event` is the `OrderCreated` built in the Events section above.
    let wake = producer.enqueue(txn, event).await?;
    Ok(((), wake))
})).await?;
```

`enqueue` refuses an event that already carries a field the producer stamps (`source`, `meta`, the broker-stamped members), then checks the envelope rules and the event type's schema before it writes the outbox row. It makes no Event Broker call, so nothing remote runs inside the transaction. `build()` prepares every event type the declared patterns match unless `.lazy_schema_loading()` is set; a lazy setup refuses an unprepared type with `SchemaNotPrepared`, so call `prepare_event_type(..)` on the setup before `start`, or on the producer before opening the transaction. The producer stamps its own `source` on every event.

A registration key is non-blank, carries no leading or trailing whitespace, and is at most 255 bytes. An outbox queue name follows the same three rules and uses only ASCII letters, digits, `.`, `_` and `-`, starting and ending with a letter or digit (toolkit-db's queue-name rule). A client agent is printable ASCII, 1-256 bytes.

### Producer configuration matrix

| Surface | Deduplication | Local DB | Producer id | Multi-instance notes |
|---|---|---|---|---|
| `DirectProducer` | Always on (`ProducerMode::Chained` by default, or `Monotonic`) | No | Fresh broker-issued id per build | Deduplication resets on restart; earlier ids remain until the registration reaper (#5651) |
| `OutboxSetup` / `OutboxProducer` | `OutboxRegistration::Stateless` | Yes | None | Uses the DB for the outbox only, not for a producer id |
| `OutboxSetup` / `OutboxProducer` | `OutboxRegistration::managed(mode, key)` | Yes | Loaded or registered broker-issued id, one per outbox partition | Preferred durable chained/monotonic outbox path |

Producer ids are always broker-issued. The SDK does not mint producer ids and
does not persist a separate last-sent-sequence table. A `DirectProducer` keeps
its sequence state in memory, read from Event Broker cursors when it is built.
Outbox producers use toolkit-db `OutboxMessage.seq` as the durable local
sequence and Event Broker cursors as the authoritative accepted sequence.

One `OutboxSetup` queue carries every topic the setup declares.
The SDK maps each event to a producer outbox partition by its own rule; it
derives no broker partition, which the backend assigns from the partition key.
A partitioned producer registers one producer id per producer partition, each a
sequence space of its own, shared by every topic that partition publishes to.

The service owns the toolkit-db outbox lifecycle: it runs the outbox migrations, configures the `OutboxBuilder` (profile, table prefix, tuning) and stops the handle. `OutboxSetup::start` registers the producer's queue with its leased processor on that builder and starts it. A service that runs queues of its own on the same outbox calls `OutboxSetup::register` instead, which returns the queue builder and an `OutboxBinder`; it starts the outbox itself and binds the handle it started (`OutboxBinder::bind`).

---

## Consumer quick-start

Consumers use a **typestate builder** for commit mode:

| Builder state | Outcome enum | Commit handle | Use when |
|---|---|---|---|
| `offset_manager(InMemoryOffsetManager)` | `HandlerOutcome` or `BatchHandlerOutcome` | None | Simple, in-process cursor |
| `offset_manager(custom CommitOffset)` | `HandlerOutcome` or `BatchHandlerOutcome` | None | Remote or custom cursor |
| `offset_manager(LocalDbOffsetManager)` | `HandlerOutcome` | `TxCommitHandle<LocalDbOffsetManager>` | Atomic DB cursor |
| `.route().topic(..).event::<P>(Undecodable)` | `HandlerOutcome` or `BatchHandlerOutcome`, payload decoded as `P` | None | Typed route; the policy for an undecodable event sits on the route |
| `.route().topic(..).event::<P>(TxUndecodable)` | `HandlerOutcome`, payload decoded as `P` | `TxCommitHandle<LocalDbOffsetManager>` | Typed transactional route (`db` feature) |

Dead-letter behavior is handler-owned policy. If a permanent failure should be parked, the
handler writes it through `event_broker_sdk::dlq` helpers or application code, then returns
`Success` only after the parking operation is durable. If parking fails, return retry or an
error so the source offset does not advance.

A consumer joins and reads as the `SecurityContext` passed to `.security_context(..)`
(over REST, with the context's bearer token when it carries one, or with the token of its
`RestBroker`'s token provider: see [Service identity over REST](#service-identity-over-rest)).
`start()` refuses a context whose subject or tenant id is nil unless it carries a bearer
token, with `InvalidConsumerOptions`, so the default `SecurityContext::anonymous()` is
refused. `ConsumerBuilder::require_identity()` runs the same check without starting.

A consumer reads `OwnershipFilter::OnlyMine` by default: the events of the caller's tenant
whose `subject_owner` is the caller. An event with no `subject_owner` is never delivered to
it; reading unowned events needs `ConsumerBuilder::ownership_filter(OwnershipFilter::EntireTenant)`,
which the examples below set. `ConsumerBuilder::subject_tenant(..)` names another tenant to
read, which `OnlyMine` refuses.
`start()` also refuses, with `InvalidConsumerOptions`, settings that resolve to invalid
values, `parallelism(0)`, a group named by `ConsumerGroupRef::gts(..)` and invalid routes;
it returns the broker's error when the broker cannot list the event types or create the
consumer's anonymous group, and `Internal` for a builder made with `new_unbound()`.

### Single-event consumer

```rust
use event_broker_sdk::{
    ConsumerBuilder, ConsumerError, ConsumerGroupRef, ConsumerProfile, Delivery, EventHandler,
    EventV1, Fallback, GtsIdPattern, GtsInstanceId, HandlerOutcome, InMemoryOffsetManager,
    OwnershipFilter, SubscriptionInterest,
};

struct BillingProjector;

#[async_trait]
impl EventHandler<serde_json::Value> for BillingProjector {
    async fn handle(&self, event: EventV1, delivery: &Delivery)
        -> Result<HandlerOutcome, ConsumerError>
    {
        // match on event.event_type() and process; delivery.attempts() is 1 on the
        // first call and grows with each redelivery
        Ok(HandlerOutcome::Success)
    }
}

let orders_topic = GtsInstanceId::try_new("gts.cf.core.events.topic.v1~acme.shop.orders.events.v1")?;
let orders_interest = SubscriptionInterest::builder()
    .topic(orders_topic.clone())
    .types([GtsIdPattern::try_new("gts.cf.core.events.event.v1~acme.shop.orders.*")?])
    .build()?;

let handle = ConsumerBuilder::new(broker.clone())
    .group(ConsumerGroupRef::auto_anonymous("billing-projector"))
    .security_context(ctx.clone())
    .subscription_interests([orders_interest.clone()])
    .ownership_filter(OwnershipFilter::EntireTenant)
    .profile(ConsumerProfile::low_latency())
    .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
    .handler(BillingProjector)
    .start()
    .await?;

handle.stop().await?;
```

### Batch consumer

```rust
use event_broker_sdk::{
    BatchHandler, BatchHandlerOutcome, ConsumerBatching, ConsumerBuilder, ConsumerError,
    ConsumerGroupRef, ConsumerRetry, Delivery, EventBatch, Fallback, InMemoryOffsetManager,
};
use std::time::Duration;

struct BatchProjector;

#[async_trait]
impl BatchHandler<serde_json::Value> for BatchProjector {
    async fn handle_batch(&self, batch: &EventBatch<'_, serde_json::Value>, delivery: &Delivery)
        -> Result<BatchHandlerOutcome, ConsumerError>
    {
        let chunk = batch.next_chunk(batch.len());
        for event in chunk {
            // process events from delivery.partition() of delivery.topic()
        }
        Ok(BatchHandlerOutcome::AdvanceThrough {
            offset: chunk
                .last()
                .expect("non-empty batch")
                .sequence()
                .expect("a delivered event is stamped"),
        })
    }
}

let handle = ConsumerBuilder::new(broker.clone())
    .group(ConsumerGroupRef::auto_anonymous("billing-batch"))
    .security_context(ctx.clone())
    .subscription_interests([orders_interest.clone()])
    .ownership_filter(OwnershipFilter::EntireTenant)
    .batching(ConsumerBatching { max_events: 128, max_wait: Duration::from_millis(250) })
    .retry(ConsumerRetry {
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(5),
    })
    .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
    .batch_handler(BatchProjector)
    .start()
    .await?;
```

`event.sequence()` is an `Option`; it is always set on a delivered event. A handler error is
reported and treated as `Retry`.

`.retry(..)` sets the backoff of the handler. `.recovery(ConsumerRecovery { .. })` sets how
the consumer JOINs again after a first JOIN that failed in transport or a lost stream. The
wait after the n-th failure in a row is random between half of
`min(base_delay * 2^(n-1), max_delay)` and the whole of it, and the consumer's slot ends with
`SubscriptionRecoveryExhausted` at failure `max_attempts + 1`. The first JOIN has its own
`max_attempts`; the re-JOINs start over each time a stream opens. The defaults are a
`base_delay` of 250 ms, a `max_delay` of 5 s and 16 attempts, in every profile: the 16 waits
take 31 to 63 s in all.

A typed batch route decodes the batch as `P` and hands the handler an
`EventBatch<'_, P>` (see the next section for the route). Its rules:

- The batch is decoded in delivery order, up to the first event that does not decode. The
  handler gets the events before it, the typed prefix. A non-empty batch whose events all
  decode goes to the handler whole, and its outcome passes through unchanged.
- The route's `Undecodable` policy runs on the first undecodable event, after the handler
  succeeded or advanced through the whole prefix. `Stall` advances through the prefix and
  stops at the event (with no prefix it retries). `Skip` advances past the event and
  reports it as `ConsumerRuntimeEvent::EventSkipped`. `Fallback(h)` hands the raw event to
  `h`: its `Success` advances past the event, its `Retry` advances through the prefix, or
  with no prefix retries.
- The events after the undecodable one are not decoded, and no outcome advances through
  them.
- An error from the handler or a fallback handler is reported and the whole batch is
  retried, so a prefix the handler already handled is handed to it again.

### Routed handlers

A route sends the events of one topic and event type to its own handler; every other event
goes to the default handler. A route names its topic with a `GtsInstanceId` and its event
type with a `GtsIdPattern`.

```rust
use event_broker_sdk::{GtsIdPattern, GtsInstanceId};

let handle = ConsumerBuilder::new(broker.clone())
    .group(ConsumerGroupRef::auto_anonymous("commerce-router"))
    .security_context(ctx.clone())
    .subscription_interests([orders_interest.clone()])
    .ownership_filter(OwnershipFilter::EntireTenant)
    .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
    .default_handler(DefaultProjector)
    .route()
    .topic(orders_topic.clone())
    .event_type(GtsIdPattern::try_new("gts.cf.core.events.event.v1~acme.shop.orders.refunded.v1~")?)
    .handler(RefundProjector)
    .start()
    .await?;
```

`DefaultProjector` and `RefundProjector` implement `EventHandler<serde_json::Value>`.

A typed route decodes each event as a payload type `P` and hands its handler an
`EventV1<P>`. The `Undecodable` policy sits on the route and says what happens to an event
whose data does not decode as `P`:

- `Undecodable::Stall` retries the event; the partition does not move past it, and no
  handler is called.
- `Undecodable::Skip` advances past the event and reports it to the runtime listeners as
  `ConsumerRuntimeEvent::EventSkipped`.
- `Undecodable::Fallback(h)` hands the raw `EventV1` to `h`, an
  `EventHandler<serde_json::Value>`; its `Success` advances past the event.

The route serves the events of `P`'s type and of the types derived from it.

```rust
use std::sync::Arc;

use event_broker_sdk::{
    ConsumerRuntimeEvent, ConsumerRuntimeListener, Delivery, EventHandler, EventV1,
    HandlerOutcome, Undecodable,
};

// `OrderCreatedV1` is the payload declared in the Events section above.
struct OrderCreatedProjector;

#[async_trait]
impl EventHandler<OrderCreatedV1> for OrderCreatedProjector {
    async fn handle(&self, event: EventV1<OrderCreatedV1>, delivery: &Delivery)
        -> Result<HandlerOutcome, ConsumerError>
    {
        // event.data() is Some(&OrderCreatedV1) for an event with data
        Ok(HandlerOutcome::Success)
    }
}

struct SkipLogger;

#[async_trait]
impl ConsumerRuntimeListener for SkipLogger {
    async fn on_consumer_event(&self, event: &ConsumerRuntimeEvent) -> Result<(), ConsumerError> {
        if let ConsumerRuntimeEvent::EventSkipped { sequence, event_type, category, .. } = event {
            // count or log the skipped event; it carries no part of the data
        }
        Ok(())
    }
}

let handle = ConsumerBuilder::new(broker.clone())
    .group(ConsumerGroupRef::auto_anonymous("orders-typed"))
    .security_context(ctx.clone())
    .subscription_interests([orders_interest.clone()])
    .ownership_filter(OwnershipFilter::EntireTenant)
    .register_listener(SkipLogger)
    .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
    .default_handler(DefaultProjector)
    .route()
    .topic(orders_topic.clone())
    .event::<OrderCreatedV1>(Undecodable::Skip)
    .handler(OrderCreatedProjector)
    .start()
    .await?;
```

`.batch_handler(..)` on the same route takes a `BatchHandler<OrderCreatedV1>` and follows the
typed batch rules in the Batch consumer section.

### Consumer with DB cursor and outbox-backed DLQ (`outbox` feature)

```rust
use std::sync::Arc;

use event_broker_sdk::dlq::{ConsumerDlqOutbox, DeadLetterRecord};
use event_broker_sdk::{
    ConsumerBuilder, ConsumerError, Delivery, EventV1, Fallback, HandlerOutcome,
    LocalDbOffsetManager, TxCommitHandle, TxEventHandler,
};

#[async_trait]
impl TxEventHandler<serde_json::Value, LocalDbOffsetManager> for MyHandler {
    async fn handle(
        &self,
        event: EventV1,
        delivery: &Delivery,
        commit: TxCommitHandle<LocalDbOffsetManager>,
    )
        -> Result<HandlerOutcome, ConsumerError>
    {
        let sequence = event.sequence().expect("a delivered event is stamped");

        if delivery.attempts() > 5 {
            // attempts defaults to delivery.attempts()
            let record = DeadLetterRecord::builder(&event, delivery, "too many retries")
                .build();

            // in_transaction fires the returned wake only if the transaction
            // commits. Enqueue last, so an error on the offset write never drops
            // an unfired wake.
            toolkit_db::outbox::in_transaction(&self.db, |tx| Box::pin(async move {
                commit.commit_offset_in_tx(tx, sequence).await?;
                let wake = self.dlq.enqueue(tx, record).await?;
                Ok(((), wake))
            })).await?;

            return Ok(HandlerOutcome::Success);
        }

        self.db.transaction_ref(|tx| {
            Box::pin(async move {
                self.project(tx, &event).await?;
                commit.commit_offset_in_tx(tx, sequence).await?; // offset + business state atomic
                Ok(())
            })
        }).await?;

        Ok(HandlerOutcome::Success)
    }
}

// This starts the service-owned DLQ outbox queue. The SDK helper only enqueues
// a durable handoff record; your outbox processor owns final DLQ delivery.
let outbox_handle = toolkit_db::outbox::Outbox::builder(db.clone())
    .queue("consumer-dlq", toolkit_db::outbox::Partitions::of(4))
    .leased(MyDlqProcessor)
    .start()
    .await?;

let dlq = ConsumerDlqOutbox::builder(Arc::clone(outbox_handle.outbox()))
    .queue("consumer-dlq")
    .partitions(4)
    .build();

let handle = ConsumerBuilder::new(broker.clone())
    .group(...)
    .security_context(ctx.clone())
    .subscription_interests([...])
    .offset_manager(LocalDbOffsetManager::new(db.clone(), Fallback::Earliest))
    .handler(MyHandler { db, dlq })
    .start()
    .await?;
```

If the main business transaction already rolled back, open a new transaction for
the DLQ handoff and offset skip. If that DLQ transaction fails, return an error
from the handler so the source offset is not advanced. Services that need a
custom table, remote sink, or in-memory parking can still implement
`DeadLetterSink` directly.

A typed transactional route decodes each event as `P` and hands a
`TxEventHandler<P, LocalDbOffsetManager>` the `EventV1<P>` with its commit handle. Its
policy is `TxUndecodable`, which has no `Skip`: a transactional handler advances the
consumer only by committing an offset in its own transaction, and the route has none.

- `TxUndecodable::Stall` retries the event; nothing is committed and no handler is called.
  The runtime delivers one event per call (batching: #5814), so `Stall` stops at the
  undecodable event.
- `TxUndecodable::Fallback(h)` hands the raw `EventV1` and the commit handle to `h`, a
  `TxEventHandler<serde_json::Value, LocalDbOffsetManager>`; its outcome passes through.

```rust
use event_broker_sdk::TxUndecodable;

// `TypedOrderHandler` implements `TxEventHandler<OrderCreatedV1, LocalDbOffsetManager>`.
let handle = ConsumerBuilder::new(broker.clone())
    .group(ConsumerGroupRef::auto_anonymous("orders-typed-tx"))
    .security_context(ctx.clone())
    .subscription_interests([orders_interest.clone()])
    .ownership_filter(OwnershipFilter::EntireTenant)
    .offset_manager(LocalDbOffsetManager::new(db.clone(), Fallback::Earliest))
    .route()
    .topic(orders_topic.clone())
    .event::<OrderCreatedV1>(TxUndecodable::Stall)
    .handler(TypedOrderHandler { db })
    .start()
    .await?;
```

A transactional handler whose transaction rolls back after `commit_offset_in_tx` must not
return `Success`: return `Retry` or an error. `commit_offset_in_tx` records the offset when
the offset manager's write returns, before the transaction commits.

## Service identity over REST

A service that calls the broker as itself (a worker, a scheduler) runs longer than one
access token lives, while a consumer or a producer keeps the `SecurityContext` it was
built with. Give its `RestBroker` the platform token provider: the client then sends the
provider's current token on every request, stream connect and reconnect, and never the
context's.

```rust
use toolkit_auth::{ClientCredentials, OAuthClientConfig, TokenEndpoint, TokenProvider};

let tokens = TokenProvider::new(OAuthClientConfig::new(
    TokenEndpoint::Issuer(issuer_url),
    "billing-worker",
    ClientCredentials::SecretBasic(client_secret),
))?;
let broker = RestBroker::new(broker_url)?.with_token_provider(tokens.clone())?;
```

Such a client speaks for that one client: build one per service identity, and give the
consumers and producers that use it a context naming the same subject and tenant, such as
the context built by `result.security_context(&token)` when `AuthNResolverApi::authenticate`
returns `AuthenticationOutcome::Authenticated(result)` for the provider's first token.
A client that forwards each user's own token is built without a provider. In process
(`LocalBroker`) no bearer is sent, and nothing changes.

## TLS between processes

`RestBroker::new` keeps the `toolkit-http` defaults: `https` against the WebPKI roots, and
plaintext `http` outside FIPS builds. A client inside a Gears process passes the process's
inter-process TLS settings
([ADR-0013](../../../../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md),
[chapter 17](../../../../docs/toolkit_unified_system/17_mtls_between_processes.md)):

```rust
use event_broker_sdk::rest::{RestBroker, RestTls};

// In `Gear::init`. Outside a bootstrapped process `client_tls()` is `None`.
let tls = ctx.client_tls().map_or_else(RestTls::default, RestTls::process);
let broker = RestBroker::new(broker_url)?
    .with_tls(tls)?
    .with_token_provider(tokens.clone())?;
```

| `tls.between_processes` | What the client does |
|---|---|
| `native` | `https` with the default client bundle (`tls.client.bundle`): its `ca` verifies the broker, its certificate is the client identity. Plaintext only to a loopback IP literal; `localhost` and other names are refused. The bundle must have a `ca`, and under `tls.secure_profile` a certificate too. |
| `mesh` | Plaintext to the local proxy is allowed; the mesh protects the hop. |
| `none` | The build default. Under `tls.secure_profile` only a loopback IP literal may be dialled. |

`with_tls` checks the broker URL before any request, so a refused URL fails start-up
rather than a call. The client shares the process's bundle, so a reloaded certificate or
trust set applies to every new connection. Unary calls and delivery streams use the same
client; a later `with_sync_wait` or `with_token_provider` keeps the policy. Under a policy
the client follows no redirect, and the scheme and host checks run on the request URL and
again on every connection. To use another defined bundle, pass
`RestTls::process(settings.with_default_bundle(Some("name"))?)`, where `settings` is the
`ClientTlsContext` that `ctx.client_tls()` returned.

A client outside a Gears process (a CLI, a test) names its own trust and identity with
`RestTls::bundle(TlsBundle::load(name, spec)?)`: `https` only, verified against the bundle's
`ca`, presenting its certificate when it has one.

---

## Features

| Feature | Enables | Extra deps |
|---|---|---|
| (default) | DB-free direct producer, consumer | — |
| `db` | `LocalDbOffsetManager`, `TxCommitHandle`, `TxUndecodable`, `TxTypedRouteBuilder` | `toolkit-db` |
| `outbox` | DB-aware producer outbox helper | `db` |
| `integration` | Integration tests (gated) | — |

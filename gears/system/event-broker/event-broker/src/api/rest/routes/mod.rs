//! `OperationBuilder` route registration (DESIGN.md "Request Routing").
//! `register_ingest_routes` and `register_delivery_routes` register each
//! role's endpoints with their handlers, DTO schemas and declared responses.
//! `register_dispatcher_routes` registers the same paths as opaque forwards
//! to a resolved ingest or delivery instance, so their declared responses
//! are placeholders - the authoritative contract lives with the role
//! builders' registration of the same paths. A forwarding route's
//! `description` notes that it forwards rather than executes the operation.
//! Like the role builders, the forwarding routes require no license.
//!
//! Two routes register a bare `{id}` axum template rather than DESIGN.md's
//! literal `{id}:reset`/`{id}:seek`: matchit (axum's router, pinned to
//! `=0.8.4` by the locked axum 0.8.9) cannot mix a path parameter with
//! literal text in one segment (a git-pinned axum fix was investigated and
//! rejected; pulling in *only* the matchit fix would mean vendoring a
//! hand-patched fork). The real wire path is
//! unaffected: `{id}` captures the whole segment value including the colon
//! suffix, and the forwarded request is the client's original, untouched
//! `Request`, whose URI still carries it - see the comments at each
//! registration below.

use axum::Router;
use axum::http::StatusCode;
use std::time::Duration;
use toolkit::api::{OpenApiRegistry, OperationBuilder, ResponseSpec};

use crate::config::checks::{DISPATCHER_PUBLISH_ROUTE_TIMEOUT_SECS, PUBLISH_ROUTE_TIMEOUT_SECS};

use crate::api::rest::handlers::delivery::consumer_groups as consumer_groups_h;
use crate::api::rest::handlers::delivery::dto as delivery_dto;
use crate::api::rest::handlers::delivery::streaming as delivery_h;
use crate::api::rest::handlers::delivery::subscriptions as subscriptions_h;
use crate::api::rest::handlers::ingest::dto as ingest_dto;
use crate::api::rest::handlers::ingest::event_types as event_types_h;
use crate::api::rest::handlers::ingest::events as ingest_h;
use crate::api::rest::handlers::ingest::producers as producers_h;
use crate::api::rest::handlers::ingest::topics as topics_h;
use crate::infra::dispatcher::{proxy, router};

const INGEST_API_TAG: &str = "events";
const PRODUCERS_TAG: &str = "producers";
const TOPICS_TAG: &str = "topics";
const EVENT_TYPES_TAG: &str = "event-types";
const CONSUMER_GROUPS_TAG: &str = "consumer-groups";
const SUBSCRIPTIONS_TAG: &str = "subscriptions";

/// The 413 of a route whose handler reads the request body: api-gateway caps
/// the body at `defaults.body_limit_bytes`, answering 413 from its
/// `RequestBodyLimitLayer` when `Content-Length` is over the cap, or from the
/// `Bytes`/`Json` extractor when the body read crosses it.
const BODY_OVER_LIMIT: &str = "Payload Too Large - the request body is over the request body \
                               limit (api-gateway `defaults.body_limit_bytes`).";

/// The 413 a dispatcher node answers itself on a forwarded body route: the
/// api-gateway body limit sits in front of the forwarding handler too, and
/// the handler buffers the body under its own cap before it forwards it.
const FORWARDED_BODY_OVER_LIMIT: &str = "Payload Too Large - the request body is over the \
                                         api-gateway request body limit \
                                         (`defaults.body_limit_bytes`) or over the dispatcher's \
                                         forwarding body cap.";

/// The 415 of a route whose handler takes axum's `Json` extractor, which
/// accepts only `application/json` and `application/<subtype>+json`.
const NOT_JSON_MEDIA_TYPE: &str = "Unsupported Media Type - the request `Content-Type` is \
                                   missing or is not a JSON media type (`application/json` or \
                                   an `application/<subtype>+json` type).";

/// The 503 of a route whose handler has no cause of its own for one: only the
/// gate in front of it (`startup_gate`) answers it.
const BACKEND_NOT_STARTED: &str = "ServiceUnavailable, retryable - a storage backend of the \
                                   instance has not started yet.";

/// Adds `$filter`/`$orderby`/`limit`/`cursor` - the four list endpoints'
/// shared query-param shape (`docs/openapi.yaml`). Not `OperationBuilderODataExt`
/// (`with_odata_filter::<T>()`): these handlers use `OData` + a manual
/// `pagination::eval_filter` closure rather than a typed `FilterField` enum
/// - no typed filter registry exists here, and adding one is out of scope
///   for this change.
fn list_query_params<H, R, S, A, L>(
    builder: OperationBuilder<H, R, S, A, L>,
) -> OperationBuilder<H, R, S, A, L>
where
    H: toolkit::api::operation_builder::HandlerSlot<S>,
    A: toolkit::api::operation_builder::AuthState,
    L: toolkit::api::operation_builder::LicenseState,
{
    builder
        .query_param("$filter", false, "OData v4 filter expression")
        .query_param("$orderby", false, "OData v4 orderby expression")
        .query_param_typed(
            "limit",
            false,
            "Maximum number of items to return",
            "integer",
        )
        .query_param(
            "cursor",
            false,
            "Opaque pagination token from a previous response",
        )
}

/// The optional `Prefer: wait=N` request header (RFC 7240) both publish
/// endpoints accept: hold the response until the backend stores the events or
/// N seconds elapse, N capped by configuration. `Prefer: respond-async` names
/// the default and is a no-op.
fn prefer_wait_param() -> toolkit::api::operation_builder::ParamSpec {
    toolkit::api::operation_builder::ParamSpec::header("Prefer").description(
        "RFC 7240 preference selecting synchronous persistence. `wait=N` asks the broker to hold \
         the response until the events are stored, N seconds capped by configuration; a bare \
         `wait` uses the cap and a non-numeric value is rejected (400). `respond-async` is the \
         default (no-op).",
    )
}

/// The ingest role's endpoints of `docs/openapi.yaml`, registered when
/// `DeploymentMode::ingest_active()` (`module.rs::register_rest`).
///
/// `events:batch` is a deliberate static-segment action suffix (unlike
/// `{id}:reset`/`{id}:seek`'s templated-segment workaround for a matchit
/// routing limitation - see `action_suffix.rs`), not a naming convention
/// violation: DE0801's kebab-case-only check has no carve-out for it.
#[allow(unknown_lints)]
#[allow(de0801_api_endpoint_version)]
#[expect(
    clippy::too_many_lines,
    reason = "one declarative builder chain per ingest route; the length is the route table"
)]
pub fn register_ingest_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = OperationBuilder::post("/event-broker/v1/events")
        .operation_id("event_broker.publish_event")
        .summary("Publish a single event")
        .description(
            "Enqueue one event into the per-topic ingest outbox. Default response is 202 \
             Accepted once durably enqueued, 200 OK for an idempotent duplicate. With \
             `Prefer: wait=N` (RFC 7240, N capped by configuration) the response is held until \
             the backend stores the event: 201 Created once stored, 202 Accepted if N elapses \
             first, 200 OK when the event is a duplicate.",
        )
        .tag(INGEST_API_TAG)
        .authenticated()
        .no_license_required()
        .request_timeout(Duration::from_secs(PUBLISH_ROUTE_TIMEOUT_SECS))
        .param(prefer_wait_param())
        .json_request::<ingest_dto::PublishEventRequest>(openapi, "Event to publish")
        .handler(ingest_h::publish_event)
        .no_content_response(
            StatusCode::CREATED,
            "Stored - `Prefer: wait=N` was satisfied: the backend has the event",
        )
        .no_content_response(
            StatusCode::ACCEPTED,
            "Accepted, durably enqueued in the outbox (or `Prefer: wait=N` elapsed first)",
        )
        .no_content_response(
            StatusCode::OK,
            "Idempotent duplicate - the event is already durable; nothing is written",
        )
        .problem_response(
            openapi,
            StatusCode::PRECONDITION_FAILED,
            "SequenceViolation - the event neither advances nor duplicates the producer \
             chain's committed `last_sequence`.",
        )
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            "EventTooLarge - the event's encoding is over the 60 KiB per-event limit; or Payload \
             Too Large - the request body is over the request body limit (api-gateway \
             `defaults.body_limit_bytes`).",
        )
        .problem_response(
            openapi,
            StatusCode::UNPROCESSABLE_ENTITY,
            "SchemaViolation - the event `data` does not satisfy the event type's \
             `data_schema`.",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the topic is not yet provisioned, the broker's \
             database or ingest pipeline is unavailable (including a producer-chain write \
             that exhausted its contention retries), or no ingest instance is reachable.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/events:batch")
        .operation_id("event_broker.publish_batch")
        .summary("Publish a batch of events (atomic per topic)")
        .description(
            "Atomic per-topic batch of up to 100 events. All-or-nothing per topic; mixing \
             topics in one batch is rejected. `Prefer: wait=N` applies to the batch as a \
             whole, with the status codes of a single publish.",
        )
        .tag(INGEST_API_TAG)
        .authenticated()
        .no_license_required()
        .request_timeout(Duration::from_secs(PUBLISH_ROUTE_TIMEOUT_SECS))
        .param(prefer_wait_param())
        .json_request::<ingest_dto::PublishBatchRequest>(openapi, "Batch of events to publish")
        .handler(ingest_h::publish_batch)
        .no_content_response(
            StatusCode::CREATED,
            "Stored - `Prefer: wait=N` was satisfied: the backend has every event",
        )
        .no_content_response(
            StatusCode::ACCEPTED,
            "Accepted (or `Prefer: wait=N` elapsed first)",
        )
        .no_content_response(
            StatusCode::OK,
            "Every event of the batch is a duplicate; nothing is written",
        )
        .problem_response(
            openapi,
            StatusCode::PRECONDITION_FAILED,
            "SequenceViolation - atomic batch rejection: a run neither advances nor \
             duplicates its chain's committed `last_sequence`. Nothing is enqueued.",
        )
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            "BatchTooLarge (more events than the configured max) or BatchPayloadTooLarge \
             (total payload over the configured byte ceiling), or EventTooLarge (an event's \
             encoding over the 60 KiB per-event limit), or Payload Too Large (the request body \
             over the request body limit, api-gateway `defaults.body_limit_bytes`)",
        )
        .problem_response(
            openapi,
            StatusCode::UNPROCESSABLE_ENTITY,
            "SchemaViolation - an event's `data` does not satisfy its event type's \
             `data_schema` (atomic batch rejection)",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the batch's topic is not yet provisioned, the \
             broker's database or ingest pipeline is unavailable (including a producer-chain \
             write that exhausted its contention retries), or no ingest instance is \
             reachable. Nothing is enqueued.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/producers")
        .operation_id("event_broker.register_producer")
        .summary("Register a producer and obtain a broker-minted producer_id")
        .description(
            "Mints a producer_id bound to the calling principal. Re-registration mints a \
             fresh producer_id; the broker does not reuse prior ids.",
        )
        .tag(PRODUCERS_TAG)
        .authenticated()
        .no_license_required()
        .json_request::<ingest_dto::RegisterProducerRequest>(openapi, "Producer registration")
        .handler(producers_h::register_producer)
        .json_response_with_schema::<ingest_dto::RegisterProducerResponse>(
            openapi,
            StatusCode::CREATED,
            "Producer registered; id minted",
        )
        .problem_response(openapi, StatusCode::PAYLOAD_TOO_LARGE, BODY_OVER_LIMIT)
        .problem_response(
            openapi,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            NOT_JSON_MEDIA_TYPE,
        )
        .problem_response(
            openapi,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unprocessable Entity - the body is valid JSON but does not fit the request shape: \
             a missing, unknown or mistyped field, or an unknown `mode` value.",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the producer \
             insert.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/producers/{id}/cursors")
        .operation_id("event_broker.get_producer_cursors")
        .summary("Read per-topic last_sequence for a registered producer")
        .description(
            "Returns the broker's known last_sequence per topic, for desync recovery. \
             Principal-bound.",
        )
        .tag(PRODUCERS_TAG)
        .path_param("id", "Producer id (broker-minted UUID)")
        .authenticated()
        .no_license_required()
        .handler(producers_h::get_producer_cursors)
        .json_response_with_schema::<ingest_dto::ProducerCursorsResponse>(
            openapi,
            StatusCode::OK,
            "Producer cursors (topics may be empty)",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the producer \
             read, or the producer cursor read.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    // Registered as bare `{id}` (matchit can't mix a path param with literal
    // text in one segment - same limitation `register_dispatcher_routes`
    // documents for this exact path). `producers_h::reset_producer`
    // splits the `:reset` suffix out of the captured value itself.
    // NOTE: revisit route tags on the next axum update.
    router = OperationBuilder::post("/event-broker/v1/producers/{id}")
        .operation_id("event_broker.reset_producer")
        .summary("Reset the ingest-side chain state for a producer")
        .description(
            "Operator-driven chain reset. When the request body is absent or empty, all rows \
             for the producer are cleared; when `topic`/`partition` are present, only the \
             matching row is cleared. Principal-bound.",
        )
        .tag(PRODUCERS_TAG)
        .path_param(
            "id",
            "Producer id, with the literal \":reset\" suffix (matchit limitation)",
        )
        .authenticated()
        .no_license_required()
        .json_request::<ingest_dto::ResetProducerRequest>(openapi, "Optional reset scope")
        .request_optional()
        .handler(producers_h::reset_producer)
        .no_content_response(StatusCode::OK, "Reset applied; audit record emitted")
        .problem_response(openapi, StatusCode::PAYLOAD_TOO_LARGE, BODY_OVER_LIMIT)
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the producer \
             read, or the producer chain delete.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = list_query_params(
        OperationBuilder::get("/event-broker/v1/topics")
            .operation_id("event_broker.list_topics")
            .summary("List topics visible to the caller")
            .description(
                "Returns a paginated, filterable list of topics. To retrieve a single topic \
                 by its GTS identifier use `$filter=id eq '<gts-id>'`.",
            )
            .tag(TOPICS_TAG)
            .authenticated()
            .no_license_required(),
    )
    .handler(topics_h::list_topics)
    .json_response_with_schema::<toolkit_odata::Page<ingest_dto::TopicDto>>(
        openapi,
        StatusCode::OK,
        "Page of topics",
    )
    .problem_response(
        openapi,
        StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable, retryable - the broker's database is unavailable: the topic list \
         read, or a topic's event type read.",
    )
    .standard_errors(openapi)
    .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/topics/segments")
        .operation_id("event_broker.list_topic_segments")
        .summary("Get storage segments for a (topic, partition)")
        .description("Returns the backend's segment manifest for a specific (topic, partition).")
        .tag(TOPICS_TAG)
        .query_param("topic", true, "Topic GTS id")
        .query_param_typed("partition", true, "Partition number", "integer")
        .authenticated()
        .no_license_required()
        .handler(topics_h::list_topic_segments)
        .json_response_with_schema::<ingest_dto::TopicSegmentsResponse>(
            openapi,
            StatusCode::OK,
            "Segment manifest",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database or the topic's storage backend \
             is unavailable: the topic's event type read, the topic lookup, or the segment read \
             on the backend.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = list_query_params(
        OperationBuilder::get("/event-broker/v1/event-types")
            .operation_id("event_broker.list_event_types")
            .summary("List event types visible to the caller")
            .tag(EVENT_TYPES_TAG)
            .authenticated()
            .no_license_required(),
    )
    .handler(event_types_h::list_event_types)
    .json_response_with_schema::<toolkit_odata::Page<ingest_dto::EventTypeDto>>(
        openapi,
        StatusCode::OK,
        "Page of event types",
    )
    .problem_response(
        openapi,
        StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable, retryable - the specification store is unavailable, or no ingest \
         instance is reachable.",
    )
    .standard_errors(openapi)
    .register(router, openapi);

    router
}

/// `events:stream`/`events:sse` are deliberate static-segment action
/// suffixes (see `register_ingest_routes`'s doc comment) - not a DE0801
/// naming violation.
#[allow(unknown_lints)]
#[allow(de0801_api_endpoint_version)]
#[expect(
    clippy::too_many_lines,
    reason = "one declarative builder chain per delivery route; the length is the route table"
)]
pub fn register_delivery_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = OperationBuilder::get("/event-broker/v1/events:stream")
        .operation_id("event_broker.stream_events")
        .summary("Multipart event consumption (default transport)")
        .description(
            "The default consumption endpoint, framing delivery as multipart/mixed; \
             `/v1/events:sse` serves the same frame kinds as Server-Sent Events. Long-lived: the \
             response stays open and emits frames as events arrive.",
        )
        .tag(INGEST_API_TAG)
        .query_param("subscription", true, "Subscription id")
        .authenticated()
        .no_license_required()
        .no_request_timeout()
        .handler(delivery_h::stream_events)
        .text_response(
            StatusCode::OK,
            "Long-lived multipart/mixed event stream (Transfer-Encoding chunked)",
            "multipart/mixed",
        )
        .problem_response(
            openapi,
            StatusCode::NOT_ACCEPTABLE,
            "Accept header excludes multipart/mixed",
        )
        .problem_response(openapi, StatusCode::GONE, "SubscriptionTerminated")
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the \
             consumer group read, a cursor read, or the event-type candidate query of an \
             interest group the open evaluates.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/events:sse")
        .operation_id("event_broker.sse_events")
        .summary("Server-Sent Events consumption")
        .description(
            "Browser-native text/event-stream consumption endpoint. Same frame kinds as \
             `/v1/events:stream`.",
        )
        .tag(INGEST_API_TAG)
        .query_param("subscription", true, "Subscription id")
        .authenticated()
        .no_license_required()
        .no_request_timeout()
        .handler(delivery_h::sse_events)
        .sse_json::<delivery_dto::FrameDto>(openapi, "Long-lived text/event-stream of frames")
        .problem_response(
            openapi,
            StatusCode::NOT_ACCEPTABLE,
            "Accept header excludes text/event-stream",
        )
        .problem_response(openapi, StatusCode::GONE, "SubscriptionTerminated")
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the \
             consumer group read, a cursor read, or the event-type candidate query of an \
             interest group the open evaluates.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/consumer-groups")
        .operation_id("event_broker.create_consumer_group")
        .summary("Register an anonymous consumer group (broker-minted id)")
        .description(
            "Mints `gts.cf.core.events.consumer_group.v1~<uuid>` server-side. The minted \
             identifier is returned in the response body and the Location header.",
        )
        .tag(CONSUMER_GROUPS_TAG)
        .authenticated()
        .no_license_required()
        .json_request::<delivery_dto::CreateConsumerGroupRequest>(
            openapi,
            "Optional client_agent/description",
        )
        .request_optional()
        .handler(consumer_groups_h::create_consumer_group)
        .json_response_with_schema::<delivery_dto::ConsumerGroupDto>(
            openapi,
            StatusCode::CREATED,
            "Created",
        )
        .problem_response(openapi, StatusCode::PAYLOAD_TOO_LARGE, BODY_OVER_LIMIT)
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the \
             consumer group insert.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = list_query_params(
        OperationBuilder::get("/event-broker/v1/consumer-groups")
            .operation_id("event_broker.list_consumer_groups")
            .summary("List consumer groups visible to the caller")
            .tag(CONSUMER_GROUPS_TAG)
            .authenticated()
            .no_license_required(),
    )
    .handler(consumer_groups_h::list_consumer_groups)
    .json_response_with_schema::<toolkit_odata::Page<delivery_dto::ConsumerGroupDto>>(
        openapi,
        StatusCode::OK,
        "Page of consumer groups",
    )
    .problem_response(
        openapi,
        StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable, retryable - the broker's database is unavailable: the \
         consumer group list read.",
    )
    .standard_errors(openapi)
    .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/consumer-groups/{id}")
        .operation_id("event_broker.get_consumer_group")
        .summary("Read a registered consumer group")
        .tag(CONSUMER_GROUPS_TAG)
        .path_param("id", "Full GTS consumer-group identifier (URL-encoded)")
        .authenticated()
        .no_license_required()
        .handler(consumer_groups_h::get_consumer_group)
        .json_response_with_schema::<delivery_dto::ConsumerGroupDto>(
            openapi,
            StatusCode::OK,
            "Consumer group record",
        )
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "Unimplemented - `id` is a named group (a valid consumer-group id whose suffix is \
             not a UUID); only anonymous groups are served.",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the \
             consumer group read.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete("/event-broker/v1/consumer-groups/{id}")
        .operation_id("event_broker.delete_consumer_group")
        .summary("Remove a consumer group from the registry")
        .description("Allowed only when there are no active members.")
        .tag(CONSUMER_GROUPS_TAG)
        .path_param("id", "Full GTS consumer-group identifier (URL-encoded)")
        .authenticated()
        .no_license_required()
        .handler(consumer_groups_h::delete_consumer_group)
        .no_content_response(StatusCode::NO_CONTENT, "Deleted")
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "Unimplemented - `id` is a named group (a valid consumer-group id whose suffix is \
             not a UUID); only anonymous groups are served.",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database is unavailable: the \
             consumer group read, or the consumer group delete.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/subscriptions")
        .operation_id("event_broker.join_subscription")
        .summary("JOIN - register a subscription against a consumer group")
        .description(
            "Creates a subscription with one or more typed-filter interests[] entries (at least \
             one not yet enforced, tracked in #5978).",
        )
        .tag(SUBSCRIPTIONS_TAG)
        .authenticated()
        .no_license_required()
        .json_request::<delivery_dto::JoinSubscriptionRequest>(openapi, "JOIN request")
        .handler(subscriptions_h::join_subscription)
        .json_response_with_schema::<delivery_dto::JoinSubscriptionResponseDto>(
            openapi,
            StatusCode::CREATED,
            "Subscription created; assignment computed",
        )
        .problem_response(openapi, StatusCode::PAYLOAD_TOO_LARGE, BODY_OVER_LIMIT)
        .problem_response(
            openapi,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            NOT_JSON_MEDIA_TYPE,
        )
        .problem_response(
            openapi,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unprocessable Entity - the body is valid JSON but does not fit the request shape: \
             a missing, unknown or mistyped field, or an unknown enum value.",
        )
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "Unimplemented - `consumer_group` is a named group (a valid consumer-group id whose \
             suffix is not a UUID); only anonymous groups are served.",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database or cluster cache is \
             unavailable: the consumer group read, the event-type candidate query of an interest \
             group, the registered-type lookup on a topic with more than 256 event types, the \
             topic lookup, or a routing-marker write.",
        )
        .standard_errors(openapi)
        .error_429(openapi)
        .register(router, openapi);

    router = list_query_params(
        OperationBuilder::get("/event-broker/v1/subscriptions")
            .operation_id("event_broker.list_subscriptions")
            .summary("List active subscriptions visible to the caller")
            .tag(SUBSCRIPTIONS_TAG)
            .authenticated()
            .no_license_required(),
    )
    .handler(subscriptions_h::list_subscriptions)
    .json_response_with_schema::<toolkit_odata::Page<delivery_dto::SubscriptionDto>>(
        openapi,
        StatusCode::OK,
        "Page of subscriptions (may be empty)",
    )
    .problem_response(
        openapi,
        StatusCode::SERVICE_UNAVAILABLE,
        BACKEND_NOT_STARTED,
    )
    .standard_errors(openapi)
    .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/subscriptions/{id}")
        .operation_id("event_broker.get_subscription")
        .summary("Read a single subscription by id")
        .tag(SUBSCRIPTIONS_TAG)
        .path_param("id", "Subscription id")
        .authenticated()
        .no_license_required()
        .handler(subscriptions_h::get_subscription)
        .json_response_with_schema::<delivery_dto::SubscriptionDto>(
            openapi,
            StatusCode::OK,
            "Subscription record",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            BACKEND_NOT_STARTED,
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete("/event-broker/v1/subscriptions/{id}")
        .operation_id("event_broker.leave_subscription")
        .summary("LEAVE - terminate a subscription")
        .tag(SUBSCRIPTIONS_TAG)
        .path_param("id", "Subscription id")
        .authenticated()
        .no_license_required()
        .handler(subscriptions_h::leave_subscription)
        .no_content_response(
            StatusCode::NO_CONTENT,
            "Subscription removed; rebalance triggered",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            BACKEND_NOT_STARTED,
        )
        .standard_errors(openapi)
        .register(router, openapi);

    // Registered as bare `{id}` - same matchit limitation and mechanism as
    // `/v1/producers/{id}` above. Same literal path string as the GET/DELETE
    // registrations above, so axum merges all three into one route entry
    // rather than conflicting (`axum::routing::path_router::PathRouter::route`
    // merges method routers for identical path strings).
    router = OperationBuilder::post("/event-broker/v1/subscriptions/{id}")
        .operation_id("event_broker.seek_subscription")
        .summary("SEEK - set the group cursor for assigned (topic, partition) pairs")
        .description(
            "Pre-stream-only: the consumer SDK calls it once after JOIN (before opening \
             `:stream`) to declare the starting position for each assigned partition.",
        )
        .tag(SUBSCRIPTIONS_TAG)
        .path_param(
            "id",
            "Subscription id, with the literal \":seek\" suffix (matchit limitation)",
        )
        .authenticated()
        .no_license_required()
        .json_request::<delivery_dto::SeekSubscriptionRequest>(
            openapi,
            "Per-partition seek positions",
        )
        .handler(subscriptions_h::seek_subscription)
        .json_response_with_schema::<delivery_dto::SeekResponse>(
            openapi,
            StatusCode::OK,
            "Cursor seeded/updated; resolved integer offsets per partition",
        )
        .problem_response(
            openapi,
            StatusCode::PRECONDITION_FAILED,
            "TopologyVersionMismatch - `topology_version` differs from the subscription's current \
             one (a concurrent rebalance moved the assignment); the caller re-reads the \
             subscription and re-seeks.",
        )
        .problem_response(openapi, StatusCode::PAYLOAD_TOO_LARGE, BODY_OVER_LIMIT)
        .problem_response(
            openapi,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            NOT_JSON_MEDIA_TYPE,
        )
        .problem_response(
            openapi,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unprocessable Entity - the body is valid JSON but does not fit the request shape: \
             a missing, unknown or mistyped field.",
        )
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable, retryable - the broker's database or the topic's storage backend \
             is unavailable: the consumer group read, the topic lookup, the resolution of a \
             position on the backend, or a cursor write.",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    router
}

pub fn register_dispatcher_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = register_ingest_forwarding_routes(router, openapi);
    router = register_delivery_forwarding_routes(router, openapi);
    register_shared_forwarding_routes(router, openapi)
}

/// A placeholder success response for an opaque proxy route: the real shape
/// is whatever the resolved instance returns, documented by the role
/// builders' registration of the same path (`register_ingest_routes`,
/// `register_delivery_routes`).
fn proxied_response(status: axum::http::StatusCode) -> ResponseSpec {
    ResponseSpec::new(
        status.as_u16(),
        "application/json",
        "Proxied verbatim from the resolved instance - see the underlying operation's own \
         documentation for the concrete response shape.",
        None,
    )
}

/// [`proxied_response`] for a route whose resolved instance answers without
/// a body.
fn proxied_body_less_response(status: axum::http::StatusCode) -> ResponseSpec {
    let mut response = proxied_response(status);
    response.content_type = "";
    response
}

/// The forwarding note appended via `.description()`, distinct from
/// `summary`, which carries the dispatcher's own short "what it does" text.
fn forwarded_to(role: &str) -> String {
    format!("Forwarded to the resolved {role} instance.")
}

const INGEST_TAG: &str = "Dispatcher (Ingest)";
const DELIVERY_TAG: &str = "Dispatcher (Delivery)";
const SHARED_TAG: &str = "Dispatcher (Shared)";

/// `events:batch` is a deliberate static-segment action suffix (see
/// `register_ingest_routes`'s doc comment) - not a DE0801 naming violation.
#[allow(unknown_lints)]
#[allow(de0801_api_endpoint_version)]
fn register_ingest_forwarding_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = OperationBuilder::post("/event-broker/v1/events")
        .operation_id("event_broker.dispatcher.publish_event")
        .summary("Publish single event")
        .description(forwarded_to("ingest"))
        .tag(INGEST_TAG)
        .authenticated()
        .no_license_required()
        .request_timeout(Duration::from_secs(DISPATCHER_PUBLISH_ROUTE_TIMEOUT_SECS))
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/events:batch")
        .operation_id("event_broker.dispatcher.publish_batch")
        .summary("Publish batch of events")
        .description(forwarded_to("ingest"))
        .tag(INGEST_TAG)
        .authenticated()
        .no_license_required()
        .request_timeout(Duration::from_secs(DISPATCHER_PUBLISH_ROUTE_TIMEOUT_SECS))
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/producers")
        .operation_id("event_broker.dispatcher.register_producer")
        .summary("Register a producer (mint producer_id)")
        .description(forwarded_to("ingest"))
        .tag(INGEST_TAG)
        .authenticated()
        .no_license_required()
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/producers/{id}/cursors")
        .operation_id("event_broker.dispatcher.get_producer_cursors")
        .summary("Read per-topic last_sequence for desync recovery")
        .description(forwarded_to("ingest"))
        .tag(INGEST_TAG)
        .path_param("id", "Producer id")
        .authenticated()
        .no_license_required()
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    // Registered as bare `{id}` (see module doc comment above - matchit
    // limitation). `{id}` captures "xyz:reset" whole; the real `:reset` wire
    // path survives because `proxy::handle` forwards the untouched `Request`.
    router = OperationBuilder::post("/event-broker/v1/producers/{id}")
        .operation_id("event_broker.dispatcher.reset_producer")
        .summary("Operator-driven chain reset (preserves producer_id)")
        .description(forwarded_to("ingest"))
        .tag(INGEST_TAG)
        .path_param(
            "id",
            "Producer id, with the literal \":reset\" suffix (matchit limitation)",
        )
        .authenticated()
        .no_license_required()
        .handler(proxy::handle)
        .response(proxied_body_less_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router
}

/// `events:stream`/`events:sse` are deliberate static-segment action
/// suffixes (see `register_ingest_routes`'s doc comment) - not a DE0801
/// naming violation.
#[allow(unknown_lints)]
#[allow(de0801_api_endpoint_version)]
fn register_delivery_forwarding_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
) -> Router {
    router = OperationBuilder::get("/event-broker/v1/events:stream")
        .operation_id("event_broker.dispatcher.stream_events")
        .summary("Multipart event stream (long-lived, one event per part)")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .authenticated()
        .no_license_required()
        .no_request_timeout()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/events:sse")
        .operation_id("event_broker.dispatcher.sse_events")
        .summary("SSE event stream (browser-native)")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .authenticated()
        .no_license_required()
        .no_request_timeout()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/consumer-groups")
        .operation_id("event_broker.dispatcher.create_consumer_group")
        .summary("Create anonymous consumer group (broker-minted id)")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/consumer-groups")
        .operation_id("event_broker.dispatcher.list_consumer_groups")
        .summary("List consumer groups")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/consumer-groups/{id}")
        .operation_id("event_broker.dispatcher.get_consumer_group")
        .summary("Read a consumer group")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .path_param("id", "Consumer group id")
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete("/event-broker/v1/consumer-groups/{id}")
        .operation_id("event_broker.dispatcher.delete_consumer_group")
        .summary("Delete a consumer group (only if no active members)")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .path_param("id", "Consumer group id")
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_body_less_response(
            axum::http::StatusCode::NO_CONTENT,
        ))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post("/event-broker/v1/subscriptions")
        .operation_id("event_broker.dispatcher.join_subscription")
        .summary("JOIN - create subscription against a consumer group")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/subscriptions")
        .operation_id("event_broker.dispatcher.list_subscriptions")
        .summary("List active subscriptions")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/subscriptions/{id}")
        .operation_id("event_broker.dispatcher.get_subscription")
        .summary("Read a single subscription")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .path_param("id", "Subscription id")
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete("/event-broker/v1/subscriptions/{id}")
        .operation_id("event_broker.dispatcher.leave_subscription")
        .summary("LEAVE - terminate a subscription")
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .path_param("id", "Subscription id")
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_body_less_response(
            axum::http::StatusCode::NO_CONTENT,
        ))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    // Registered as bare `{id}` - same matchit limitation and mechanism as
    // `/v1/producers/{id}` above.
    router = OperationBuilder::post("/event-broker/v1/subscriptions/{id}")
        .operation_id("event_broker.dispatcher.seek_subscription")
        .summary(
            "SEEK - set per-partition starting cursor; accepts integer offsets and sentinels \
             including \"at:<timestamp>\"",
        )
        .description(forwarded_to("delivery"))
        .tag(DELIVERY_TAG)
        .path_param(
            "id",
            "Subscription id, with the literal \":seek\" suffix (matchit limitation)",
        )
        .authenticated()
        .no_license_required()
        .handler(router::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .problem_response(
            openapi,
            StatusCode::PAYLOAD_TOO_LARGE,
            FORWARDED_BODY_OVER_LIMIT,
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router
}

fn register_shared_forwarding_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    // Shared routes forward to the ingest service: an arbitrary pick
    // between two equally valid targets.
    router = OperationBuilder::get("/event-broker/v1/topics")
        .operation_id("event_broker.dispatcher.list_topics")
        .summary("List topics")
        .description(forwarded_to("ingest"))
        .tag(SHARED_TAG)
        .authenticated()
        .no_license_required()
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/topics/segments")
        .operation_id("event_broker.dispatcher.list_topic_segments")
        .summary("Get topic segment manifest for a (topic, partition)")
        .description(forwarded_to("ingest"))
        .tag(SHARED_TAG)
        .authenticated()
        .no_license_required()
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::get("/event-broker/v1/event-types")
        .operation_id("event_broker.dispatcher.list_event_types")
        .summary("List event types")
        .description(forwarded_to("ingest"))
        .tag(SHARED_TAG)
        .authenticated()
        .no_license_required()
        .handler(proxy::handle)
        .response(proxied_response(axum::http::StatusCode::OK))
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi);

    router
}

/// Test-only router for `event-broker`'s own ingest/delivery REST handlers
/// (not the dispatcher-forwarding routes above). Manual route registration
/// (no `OperationBuilder`/`OpenApiRegistry`) - mirrors `oagw`'s `test_router`
/// exactly, including wiring the same canonical-error middleware so tests
/// observe realistic `Problem` responses, and injecting a fixed
/// `SecurityContext` via `Extension` since there's no real auth layer in
/// tests.
///
/// Routes are added here incrementally as each handler group lands (task
/// groups 5-9); production registration (`OperationBuilder`, task group 10)
/// is separate and unaffected by this function's shape. Gated
/// `any(test, feature = "test-utils")` like `oagw`, since the SDK's own
/// integration tests reach the harness (which holds this router) through the
/// `test-utils` feature, not only this crate's unit tests.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_router(
    state: crate::api::rest::state::HandlerState,
    ctx: toolkit_security::SecurityContext,
) -> Router {
    use crate::api::rest::handlers::delivery::consumer_groups as consumer_groups_h;
    use crate::api::rest::handlers::delivery::streaming as delivery_h;
    use crate::api::rest::handlers::delivery::subscriptions as subscriptions_h;
    use crate::api::rest::handlers::ingest::event_types as event_types_h;
    use crate::api::rest::handlers::ingest::events as ingest_h;
    use crate::api::rest::handlers::ingest::producers as producers_h;
    use crate::api::rest::handlers::ingest::topics as topics_h;
    use axum::routing::{get, post};

    Router::new()
        .route("/event-broker/v1/events", post(ingest_h::publish_event))
        .route(
            "/event-broker/v1/events:batch",
            post(ingest_h::publish_batch),
        )
        .route(
            "/event-broker/v1/producers",
            post(producers_h::register_producer),
        )
        .route(
            "/event-broker/v1/producers/{id}/cursors",
            get(producers_h::get_producer_cursors),
        )
        // Bare `{id}` - matchit can't mix a path param with literal text in
        // one segment; `producers_h::reset_producer` splits the `:reset`
        // suffix out of the captured value itself.
        .route(
            "/event-broker/v1/producers/{id}",
            post(producers_h::reset_producer),
        )
        .route("/event-broker/v1/topics", get(topics_h::list_topics))
        .route(
            "/event-broker/v1/topics/segments",
            get(topics_h::list_topic_segments),
        )
        .route(
            "/event-broker/v1/event-types",
            get(event_types_h::list_event_types),
        )
        .route(
            "/event-broker/v1/consumer-groups",
            post(consumer_groups_h::create_consumer_group)
                .get(consumer_groups_h::list_consumer_groups),
        )
        .route(
            "/event-broker/v1/consumer-groups/{id}",
            get(consumer_groups_h::get_consumer_group)
                .delete(consumer_groups_h::delete_consumer_group),
        )
        .route(
            "/event-broker/v1/subscriptions",
            post(subscriptions_h::join_subscription).get(subscriptions_h::list_subscriptions),
        )
        // `POST` here is the bare-`{id}` SEEK workaround (see
        // `producers_h::reset_producer`'s comment) - matchit conflict-detects
        // by path *shape*, not param name, so this MUST be one `.route()`
        // call with `GET`/`DELETE`/`POST` chained together, not a second
        // `.route()` call with a differently-named param (that panics at
        // router-build time as a duplicate route).
        .route(
            "/event-broker/v1/subscriptions/{id}",
            get(subscriptions_h::get_subscription)
                .delete(subscriptions_h::leave_subscription)
                .post(subscriptions_h::seek_subscription),
        )
        .route(
            "/event-broker/v1/events:stream",
            get(delivery_h::stream_events),
        )
        .route("/event-broker/v1/events:sse", get(delivery_h::sse_events))
        .layer(axum::middleware::from_fn(
            toolkit::api::canonical_error_middleware,
        ))
        .layer(axum::Extension(ctx))
        .layer(axum::Extension(state))
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod routes_tests;

#[cfg(test)]
#[path = "route_spec_recorder.rs"]
pub(in crate::api::rest) mod route_spec_recorder;

#[cfg(test)]
#[path = "ingest_routes_tests.rs"]
mod ingest_routes_tests;

#[cfg(test)]
#[path = "delivery_routes_tests.rs"]
mod delivery_routes_tests;

#[cfg(test)]
#[path = "dispatcher_routes_tests.rs"]
mod dispatcher_routes_tests;

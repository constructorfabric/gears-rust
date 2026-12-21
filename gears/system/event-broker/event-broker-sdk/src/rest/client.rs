use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use secrecy::ExposeSecret;
use serde::Serialize;
use serde::de::DeserializeOwned;
use toolkit_auth::{HttpClientBuilderExt, TokenProvider};
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_http::{HttpClient, HttpClientBuilder, HttpResponse, RequestBuilder};
use toolkit_security::SecurityContext;

use crate::api::{
    Ack, EventBrokerApi, IngestOutcome, InterestTenant, JoinRequest, ProducerCursors, ProducerMode,
    SeekPosition, SeekResult, SubscriptionAssignment,
};
use crate::error::EventBrokerError;
use crate::gts::EventV1;
use crate::ids::{ConsumerGroupId, ProducerId, SubscriptionId};
use crate::models::{
    ConsumerGroup, ConsumerGroupQuery, CreateConsumerGroupRequest, EventType, EventTypeQuery, Page,
    PartitionAssignment, PartitionRange, ResetScope, Subscription, Topic, TopicQuery, TopicSegment,
};
use crate::rest::stream;
use crate::rest::tls::RestTls;
use crate::rest::wire;
use crate::sequence::Sequence;

const V1: &str = "/event-broker/v1";

/// The headroom the client timeout keeps above the broker's hold, for the round
/// trip and the broker's own pre-wait and response work, so the final
/// `201`/`202` always arrives before the client gives up. Without it the
/// timeout would equal the hold and race the response.
const SYNC_PROCESSING_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

/// The client's per-request timeout: the caller's `sync_wait` budget plus
/// [`SYNC_PROCESSING_MARGIN`].
///
/// It bounds the time to the response *head*, not the streamed body, so a
/// long-lived delivery stream is unaffected. A synchronous publish is the only
/// call the broker holds server-side, so sizing the timeout to outlast
/// `sync_wait` keeps a held `201`/`202` from being cut off; every other call
/// (management, async publish, opening a stream) returns well inside it.
///
/// There is no fixed ceiling: `sync_wait` is the caller's own budget, so the
/// timeout tracks it - and therefore whatever hold the per-route gateway
/// deadline on the publish routes allows - rather than a hardcoded bound that
/// would cut a longer hold off. The broker still clamps the actual hold to its
/// `publish.max_wait_secs`, and api-gateway bounds every request at its own
/// deadline (answering `504` past it), so at the default `sync_wait` this
/// timeout sits just above that deadline: a stuck request surfaces as the
/// server's `504`, not an opaque client timeout, and only a fully unresponsive
/// connection waits the whole budget.
fn request_timeout(sync_wait: std::time::Duration) -> std::time::Duration {
    sync_wait.saturating_add(SYNC_PROCESSING_MARGIN)
}

/// Builds an [`HttpClient`] whose per-request timeout bounds the time to the
/// response head, under the TLS policy `tls`. Under [`Bearer::FromProvider`] the
/// client's auth layer sets the provider's current token on every request it sends,
/// each retry included. The layer waits for that token before the timeout starts,
/// so a slow or failing identity provider can hold a call longer than the timeout;
/// a token failure is a transport error, which the client retries on idempotent
/// requests.
fn build_http(
    timeout: std::time::Duration,
    bearer: &Bearer,
    tls: &RestTls,
) -> Result<HttpClient, EventBrokerError> {
    let builder = tls.configure(HttpClientBuilder::new().timeout(timeout));
    let builder = match bearer {
        Bearer::FromContext => builder,
        Bearer::FromProvider(provider) => builder.with_bearer_auth(provider.clone()),
    };
    builder
        .build()
        .map_err(|err| EventBrokerError::Transport(err.to_string()))
}

/// Where every request's bearer comes from.
enum Bearer {
    /// The bearer of the call's `SecurityContext`, when it carries one.
    FromContext,
    /// The provider's current token, on every request; the context's bearer is never sent.
    FromProvider(TokenProvider),
}

/// Wire framing for the delivery stream.
///
/// Both framings carry the same frames (`WireFrame`); they differ only in how a
/// frame is delimited on the wire. Cloud clients use multipart; browser clients
/// use SSE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamTransport {
    /// `multipart/mixed` at `/events:stream` - the default (cloud clients).
    #[default]
    Multipart,
    /// `text/event-stream` at `/events:sse` (browser clients).
    Sse,
}

/// REST-transport implementation of [`EventBrokerApi`](crate::api::EventBrokerApi).
///
/// Speaks the broker's `/event-broker/v1/...` HTTP surface. It satisfies the
/// same trait as the mock and any in-process implementation, so consumers
/// resolving `Arc<dyn EventBrokerApi>` cannot tell which one they hold.
pub struct RestBroker {
    /// Every request goes through this client; its timeout is sized from
    /// [`sync_wait`](Self::sync_wait) ([`request_timeout`]), the only hold the
    /// broker keeps server-side.
    http: HttpClient,
    base_url: String,
    framing: StreamTransport,
    debug: bool,
    /// The longest hold an [`Ack::Persisted`] publish asks the broker for (the cap
    /// on the `N` of `Prefer: wait=N`). The broker clamps it to its own configured
    /// ceiling, so a client asking for more than the broker allows simply gets the
    /// broker's maximum.
    sync_wait: std::time::Duration,
    /// Where each request's bearer comes from; [`http`](Self::http) is built for it.
    bearer: Bearer,
    /// How every connection is protected; [`http`](Self::http) is built under it.
    tls: RestTls,
}

impl RestBroker {
    /// Builds a client against `base_url` (for example `https://host:8080`),
    /// using the default multipart stream framing and the `toolkit-http` TLS
    /// defaults. A client inside a Gears process passes the process TLS
    /// settings with [`with_tls`](Self::with_tls).
    ///
    /// # Errors
    /// [`EventBrokerError::Transport`] if the underlying HTTP client cannot be
    /// constructed.
    pub fn new(base_url: impl Into<String>) -> Result<Self, EventBrokerError> {
        // A 30s default cap on `Prefer: wait=N`; the broker caps it to its own
        // `publish.max_wait_secs`, so this is an upper bound, not a demand.
        let sync_wait = std::time::Duration::from_secs(30);
        let tls = RestTls::default();
        Ok(Self {
            http: build_http(request_timeout(sync_wait), &Bearer::FromContext, &tls)?,
            base_url: base_url.into(),
            framing: StreamTransport::default(),
            debug: false,
            sync_wait,
            bearer: Bearer::FromContext,
            tls,
        })
    }

    /// Protects every connection of this client with `tls`: the process's
    /// inter-process TLS settings ([`RestTls::process`]) or a bundle of the
    /// caller's own ([`RestTls::bundle`]). The broker URL is checked against
    /// the policy first, so a URL the policy refuses fails here, before any
    /// request carries a bearer. Unary calls and delivery streams share the
    /// rebuilt HTTP client, and later [`with_sync_wait`](Self::with_sync_wait)
    /// and [`with_token_provider`](Self::with_token_provider) calls keep the
    /// policy.
    ///
    /// # Errors
    ///
    /// [`EventBrokerError::Transport`] when the policy refuses the broker URL
    /// (for example plaintext to a remote host under `native`), when the
    /// process settings lack the client bundle the mode needs, or when the
    /// HTTP client cannot be built from the bundle.
    pub fn with_tls(mut self, tls: RestTls) -> Result<Self, EventBrokerError> {
        tls.check_endpoint(&self.base_url)?;
        self.http = build_http(request_timeout(self.sync_wait), &self.bearer, &tls)?;
        self.tls = tls;
        Ok(self)
    }

    /// Sets the longest hold an [`Ack::Persisted`] publish asks the broker for
    /// (`Prefer: wait=N`); clamped by the broker to its configured ceiling.
    /// Rebuilds the HTTP client so its request timeout still outlasts the new
    /// hold ([`request_timeout`]).
    ///
    /// # Errors
    /// [`EventBrokerError::Transport`] if the rebuilt HTTP client cannot be
    /// constructed.
    pub fn with_sync_wait(mut self, wait: std::time::Duration) -> Result<Self, EventBrokerError> {
        self.http = build_http(request_timeout(wait), &self.bearer, &self.tls)?;
        self.sync_wait = wait;
        Ok(self)
    }

    /// Sends a bearer from `provider` on every request instead of the call's context's:
    /// each unary call, each retry attempt, each stream connect and reconnect. The
    /// provider keeps its token fresh, so a long-running service never sends an expired
    /// one, although the SDK keeps one context per consumer and per producer.
    ///
    /// Such a client speaks for the provider's one identity. Build one per service
    /// client, and pass contexts that name that client's subject and tenant: the SDK
    /// reads them locally. A client that forwards each user's own token is built
    /// without a provider.
    ///
    /// # Errors
    ///
    /// [`EventBrokerError::Transport`] if the rebuilt HTTP client cannot be constructed.
    pub fn with_token_provider(
        mut self,
        provider: TokenProvider,
    ) -> Result<Self, EventBrokerError> {
        let bearer = Bearer::FromProvider(provider);
        self.http = build_http(request_timeout(self.sync_wait), &bearer, &self.tls)?;
        self.bearer = bearer;
        Ok(self)
    }

    /// Selects the delivery stream framing this client opens streams with.
    #[must_use]
    pub fn with_stream_transport(mut self, framing: StreamTransport) -> Self {
        self.framing = framing;
        self
    }

    /// Turns on wire logging: every request and response is emitted at debug
    /// level on the `event_broker_sdk::rest` target (the bearer token is never
    /// logged). A dev/demo aid; off by default.
    #[must_use]
    pub fn with_debug(mut self, on: bool) -> Self {
        self.debug = on;
        self
    }

    /// Whether wire logging is on for this client.
    pub(crate) fn debug(&self) -> bool {
        self.debug
    }

    /// The HTTP client every request goes through, including opening a delivery
    /// stream.
    pub(crate) fn http(&self) -> &HttpClient {
        &self.http
    }

    /// The framing this client opens delivery streams with.
    pub(crate) fn framing(&self) -> StreamTransport {
        self.framing
    }

    /// Joins the base URL with a `/event-broker/v1`-rooted path.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim_end_matches('/'))
    }

    /// The context's bearer this client attaches by hand: the context's own, or none
    /// for a client built with a token provider, whose HTTP client sets the provider's
    /// token itself.
    pub(crate) fn context_bearer<'a>(
        &self,
        ctx: &'a SecurityContext,
    ) -> Option<&'a secrecy::SecretString> {
        match self.bearer {
            Bearer::FromContext => ctx.bearer_token(),
            Bearer::FromProvider(_) => None,
        }
    }

    /// How the wire log names a request's bearer: whether one is sent, never the token.
    pub(crate) fn authorization_label(&self, ctx: &SecurityContext) -> &'static str {
        match (&self.bearer, ctx.bearer_token()) {
            (Bearer::FromProvider(_), _) | (Bearer::FromContext, Some(_)) => "Bearer <redacted>",
            (Bearer::FromContext, None) => "<none>",
        }
    }

    /// Attaches the context's bearer, when this client sends it, so the broker
    /// authorizes the request as the caller. A client built with a token provider
    /// attaches nothing here: its HTTP client sets the provider's current token on
    /// every request. The secret is exposed only at this transport boundary.
    pub(crate) fn authed(&self, rb: RequestBuilder, ctx: &SecurityContext) -> RequestBuilder {
        match self.context_bearer(ctx) {
            Some(token) => rb.bearer_auth(token.expose_secret()),
            None => rb,
        }
    }
}

fn to_transport(err: toolkit_http::HttpError) -> EventBrokerError {
    EventBrokerError::Transport(err.to_string())
}

/// Serializes a typed wire body to a `Value` for [`RestBroker::call`], which both
/// sends and (in debug) logs it.
fn to_value<T: Serialize>(body: &T) -> Result<serde_json::Value, EventBrokerError> {
    serde_json::to_value(body).map_err(|err| EventBrokerError::Transport(err.to_string()))
}

/// Maps a non-success `(status, body)` to a typed [`EventBrokerError`] by
/// decoding the RFC 9457 problem body to a [`CanonicalError`] and inverting it.
/// A body that is not a recognizable problem becomes a transport error naming
/// the status.
fn error_from_bytes(status: u16, bytes: &[u8]) -> EventBrokerError {
    match serde_json::from_slice::<Problem>(bytes) {
        Ok(problem) => match CanonicalError::try_from(problem) {
            Ok(canonical) => EventBrokerError::from(canonical),
            Err(_) => {
                EventBrokerError::Transport(format!("broker returned {status} with a problem body"))
            }
        },
        Err(_) => EventBrokerError::Transport(format!(
            "broker returned {status} with an unrecognized body"
        )),
    }
}

/// Kept for the streaming path (`rest::stream`), which reads a response outside
/// [`RestBroker::call`]; delegates to the shared mapping.
pub(crate) async fn error_from_response(resp: HttpResponse) -> EventBrokerError {
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    error_from_bytes(status, &bytes)
}

/// The HTTP verbs the unary client issues.
#[derive(Clone, Copy)]
pub(crate) enum Method {
    Get,
    Post,
    Delete,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        }
    }
}

/// Logs a response at debug level, pretty-printing a JSON body when it is one.
pub(crate) fn log_response(status: u16, bytes: &[u8]) {
    let body = match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_default(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    };
    tracing::debug!(target: "event_broker_sdk::rest", status, "<- response\n{body}");
}

impl RestBroker {
    /// The single point every unary request passes through: builds the verb,
    /// attaches the JSON body, auths, sends, and reads the body once. It is also
    /// the one place that logs the wire exchange when debug is on.
    async fn call(
        &self,
        ctx: &SecurityContext,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(u16, Bytes), EventBrokerError> {
        self.call_with_headers(ctx, method, url, body, &[]).await
    }

    /// [`call`](Self::call) with additional request headers - the publish
    /// path's `Prefer: wait=N` (RFC 7240) rides through here.
    async fn call_with_headers(
        &self,
        ctx: &SecurityContext,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
        headers: &[(&str, &str)],
    ) -> Result<(u16, Bytes), EventBrokerError> {
        let mut rb = match method {
            Method::Get => self.http().get(url),
            Method::Post => self.http().post(url),
            Method::Delete => self.http().delete(url),
        };
        if let Some(body) = &body {
            rb = rb.json(body).map_err(to_transport)?;
        }
        for (name, value) in headers {
            rb = rb.header(name, value);
        }
        rb = self.authed(rb, ctx);
        if self.debug {
            self.log_request(method, url, ctx, body.as_ref());
        }
        let resp = rb.send().await.map_err(to_transport)?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(to_transport)?;
        if self.debug {
            log_response(status, &bytes);
        }
        Ok((status, bytes))
    }

    /// Logs the outgoing request. The bearer token is never printed - only
    /// whether one is sent - so a debug trace is safe to share.
    fn log_request(
        &self,
        method: Method,
        url: &str,
        ctx: &SecurityContext,
        body: Option<&serde_json::Value>,
    ) {
        let authorization = self.authorization_label(ctx);
        let content_type = if body.is_some() {
            "application/json"
        } else {
            "<none>"
        };
        let rendered = body
            .map(|b| serde_json::to_string_pretty(b).unwrap_or_default())
            .unwrap_or_else(|| "<none>".to_owned());
        tracing::debug!(
            target: "event_broker_sdk::rest",
            method = method.as_str(),
            url,
            authorization,
            content_type,
            "-> request\n{rendered}",
        );
    }

    async fn call_json<T: DeserializeOwned>(
        &self,
        ctx: &SecurityContext,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T, EventBrokerError> {
        let (status, bytes) = self.call(ctx, method, url, body).await?;
        if (200..300).contains(&status) {
            serde_json::from_slice::<T>(&bytes)
                .map_err(|err| EventBrokerError::Transport(err.to_string()))
        } else {
            Err(error_from_bytes(status, &bytes))
        }
    }

    async fn call_status(
        &self,
        ctx: &SecurityContext,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
    ) -> Result<u16, EventBrokerError> {
        let (status, bytes) = self.call(ctx, method, url, body).await?;
        if (200..300).contains(&status) {
            Ok(status)
        } else {
            Err(error_from_bytes(status, &bytes))
        }
    }

    /// Sends a publish `body` to `url` and reports the outcome its status names. A
    /// persisted publish asks the broker to wait with `Prefer: wait=N`.
    async fn send_publish(
        &self,
        ctx: &SecurityContext,
        url: &str,
        body: serde_json::Value,
        ack: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        let prefer = match ack {
            Ack::Accepted => None,
            Ack::Persisted { within } => Some(format!("wait={}", self.prefer_wait_secs(within))),
        };
        let headers: Vec<(&str, &str)> = prefer
            .as_deref()
            .map(|prefer| ("Prefer", prefer))
            .into_iter()
            .collect();
        let (status, bytes) = self
            .call_with_headers(ctx, Method::Post, url, Some(body), &headers)
            .await?;
        if (200..300).contains(&status) {
            Ok(outcome_from_status(status))
        } else {
            Err(error_from_bytes(status, &bytes))
        }
    }

    /// The `N` of `Prefer: wait=N` for `within`: whole seconds rounded up, at most the
    /// client's `sync_wait` rounded up the same way, and at least 1.
    fn prefer_wait_secs(&self, within: Duration) -> u64 {
        Self::whole_secs_up(within)
            .min(Self::whole_secs_up(self.sync_wait))
            .max(1)
    }

    /// `wait` in whole seconds, a fraction rounded up, as `Prefer: wait` counts it.
    fn whole_secs_up(wait: Duration) -> u64 {
        wait.as_secs()
            .saturating_add(u64::from(wait.subsec_nanos() > 0))
    }

    /// Follows `next_cursor` to accumulate every page of a list endpoint whose
    /// SDK method returns a flat `Vec`.
    async fn list_all<T: DeserializeOwned>(
        &self,
        ctx: &SecurityContext,
        path: &str,
    ) -> Result<Vec<T>, EventBrokerError> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let url = match &cursor {
                Some(c) => self.url(&format!("{path}?cursor={c}")),
                None => self.url(path),
            };
            let page: wire::PageWire<T> = self.call_json(ctx, Method::Get, &url, None).await?;
            items.extend(page.items);
            match page.page_info.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(items)
    }
}

/// Builds one interest wire body from a public [`SubscriptionInterest`].
fn interest_to_wire(interest: &crate::api::SubscriptionInterest) -> wire::InterestWire {
    let named_tenant = match interest.subject_tenant() {
        InterestTenant::Caller => None,
        InterestTenant::Tenant(tenant) => Some(tenant),
    };
    wire::InterestWire {
        topic: interest.topic().clone(),
        subject_tenant: named_tenant,
        ownership_filter: interest.ownership_filter().into(),
        barrier_mode: interest.barrier_mode().into(),
        types: interest
            .types()
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect(),
        subject_types: interest
            .subject_types()
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect(),
        filter: interest.filter().map(|f| wire::FilterSpecWire {
            engine: f.engine().clone(),
            expression: f.expression().to_owned(),
        }),
    }
}

/// Renders one `$filter` clause over a GTS id list: `field eq '<id>'` for a
/// single id, `field in ('a','b')` for several, `None` for an empty list.
fn id_filter(field: &str, ids: &[impl std::fmt::Display]) -> Option<String> {
    match ids {
        [] => None,
        [id] => Some(format!("{field} eq '{id}'")),
        ids => {
            let quoted: Vec<String> = ids.iter().map(|id| format!("'{id}'")).collect();
            Some(format!("{field} in ({})", quoted.join(",")))
        }
    }
}

/// Decodes a paged list response into the SDK's [`Page`], mapping each wire row
/// through `item_from_wire`.
fn page_from_wire<T, W>(
    page: wire::PageWire<W>,
    item_from_wire: impl FnMut(W) -> Result<T, EventBrokerError>,
) -> Result<Page<T>, EventBrokerError> {
    Ok(Page {
        items: page
            .items
            .into_iter()
            .map(item_from_wire)
            .collect::<Result<Vec<_>, _>>()?,
        next_cursor: page.page_info.next_cursor,
        prev_cursor: page.page_info.prev_cursor,
        limit: u32::try_from(page.page_info.limit).unwrap_or(u32::MAX),
    })
}

/// Parses a group's GTS instance id from a broker response into the SDK's
/// uuid-backed `ConsumerGroupId`. Only anonymous groups (`<type>~<uuid>`) are
/// supported for now; a named group's id has no uuid to carry, so it is reported
/// as a transport-level surprise rather than silently mishandled.
fn consumer_group_id_from_wire(gts: &str) -> Result<ConsumerGroupId, EventBrokerError> {
    ConsumerGroupId::try_from_gts(gts).ok_or_else(|| {
        EventBrokerError::Unimplemented("named consumer groups are not implemented".to_owned())
    })
}

/// Builds a public [`ConsumerGroup`] from its wire body.
fn consumer_group_from_wire(w: wire::ConsumerGroupWire) -> Result<ConsumerGroup, EventBrokerError> {
    Ok(ConsumerGroup {
        id: consumer_group_id_from_wire(&w.id)?,
        tenant: w.tenant,
        owner_principal: w.owner_principal,
        kind: w.kind.into(),
        description: w.description,
        created_at: w.created_at,
    })
}

/// Builds a public [`Subscription`] from its wire body. The wire also carries
/// `client_agent` and `interests`, which the SDK `Subscription` does not model.
fn subscription_from_wire(w: wire::SubscriptionWire) -> Result<Subscription, EventBrokerError> {
    let assigned = w
        .assigned
        .into_iter()
        .map(|a| {
            Ok(PartitionAssignment {
                topic: gts::GtsInstanceId::try_new(&a.topic).map_err(|err| {
                    EventBrokerError::Transport(format!(
                        "subscription carried an invalid topic: {err}"
                    ))
                })?,
                partition: u32::try_from(a.partition).unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, EventBrokerError>>()?;
    let interests = w
        .interests
        .into_iter()
        .map(interest_from_wire)
        .collect::<Result<Vec<_>, EventBrokerError>>()?;
    Ok(Subscription {
        id: SubscriptionId(w.id),
        consumer_group: consumer_group_id_from_wire(&w.consumer_group)?,
        client_agent: w.client_agent,
        interests,
        assigned,
        topology_version: w.topology_version,
        created_at: w.created_at,
    })
}

/// The JOIN `201` body -> the assignment. Only the interests that report
/// entries are kept, each by its position in the response's interests.
impl TryFrom<wire::JoinSubscriptionResponseWire> for SubscriptionAssignment {
    type Error = EventBrokerError;

    fn try_from(w: wire::JoinSubscriptionResponseWire) -> Result<Self, Self::Error> {
        let unmatched_types = w
            .interests
            .into_iter()
            .enumerate()
            .filter(|(_, interest)| !interest.unmatched_types.is_empty())
            .map(|(interest, echo)| {
                let types = echo
                    .unmatched_types
                    .iter()
                    .map(|s| {
                        gts::GtsIdPattern::try_new(s).map_err(|err| {
                            EventBrokerError::Transport(format!(
                                "subscription interest carried an invalid unmatched type: {err}"
                            ))
                        })
                    })
                    .collect::<Result<Vec<_>, EventBrokerError>>()?;
                Ok(crate::api::UnmatchedTypes { interest, types })
            })
            .collect::<Result<Vec<_>, EventBrokerError>>()?;
        Ok(SubscriptionAssignment {
            id: SubscriptionId(w.id),
            topology_version: w.topology_version,
            assigned: w
                .assigned
                .into_iter()
                .map(|a| crate::api::AssignedPartition {
                    topic: a.topic,
                    partition: u32::try_from(a.partition).unwrap_or_default(),
                })
                .collect(),
            unmatched_types,
        })
    }
}

/// Builds one public [`SubscriptionInterest`] from its wire echo, whose
/// `subject_tenant` the broker has resolved.
fn interest_from_wire(
    w: wire::InterestResponseWire,
) -> Result<crate::api::SubscriptionInterest, EventBrokerError> {
    let barrier_mode = match w.barrier_mode.as_str() {
        "ignore" => crate::api::BarrierMode::Ignore,
        _ => crate::api::BarrierMode::Respect,
    };
    let types = w
        .types
        .iter()
        .map(|s| {
            gts::GtsIdPattern::try_new(s).map_err(|err| {
                EventBrokerError::Transport(format!(
                    "subscription interest carried an invalid type pattern: {err}"
                ))
            })
        })
        .collect::<Result<Vec<_>, EventBrokerError>>()?;
    let subject_types = w
        .subject_types
        .iter()
        .map(|s| {
            gts::GtsIdPattern::try_new(s).map_err(|err| {
                EventBrokerError::Transport(format!(
                    "subscription interest carried an invalid subject type pattern: {err}"
                ))
            })
        })
        .collect::<Result<Vec<_>, EventBrokerError>>()?;
    let mut builder = crate::api::SubscriptionInterest::builder()
        .topic(w.topic)
        .subject_tenant(w.subject_tenant)
        .ownership_filter(w.ownership_filter.into())
        .barrier_mode(barrier_mode)
        .types(types)
        .subject_types(subject_types);
    if let Some(filter) = w.filter {
        builder = builder.filter(crate::api::Filter::new(filter.engine, filter.expression)?);
    }
    builder.build()
}

/// Builds a public [`EventType`] from its wire body.
fn event_type_from_wire(w: wire::EventTypeWire) -> Result<EventType, EventBrokerError> {
    Ok(EventType {
        id: gts::GtsTypeId::try_new(&w.id).map_err(|err| {
            EventBrokerError::Transport(format!("event type carried an invalid id: {err}"))
        })?,
        topic: gts::GtsInstanceId::try_new(&w.topic).map_err(|err| {
            EventBrokerError::Transport(format!("event type carried an invalid topic: {err}"))
        })?,
        description: w.description,
        allowed_subject_types: w
            .allowed_subject_types
            .iter()
            .map(|s| {
                gts::GtsIdPattern::try_new(s).map_err(|err| {
                    EventBrokerError::Transport(format!(
                        "event type carried an invalid subject-type pattern: {err}"
                    ))
                })
            })
            .collect::<Result<Vec<_>, EventBrokerError>>()?,
        partition_key: w.partition_key,
        data_schema: w.data_schema,
    })
}

/// Builds a public [`Topic`] from its wire body. The wire `description` is
/// optional but the SDK model requires it; an absent one becomes empty.
fn topic_from_wire(w: wire::TopicWire) -> Result<Topic, EventBrokerError> {
    Ok(Topic {
        id: gts::GtsInstanceId::try_new(&w.id).map_err(|err| {
            EventBrokerError::Transport(format!("topic carried an invalid id: {err}"))
        })?,
        description: w.description.unwrap_or_default(),
        retention: w.retention.and_then(|r| {
            r.parse::<toolkit_utils::iso8601_duration::Iso8601Duration>()
                .ok()
        }),
    })
}

/// The outcome a publish's success status reports: 200 when the broker
/// already holds every event, 201 when the write is confirmed durable, and 202
/// when anything was enqueued.
fn outcome_from_status(status: u16) -> IngestOutcome {
    match status {
        200 => IngestOutcome::Duplicate,
        201 => IngestOutcome::Persisted,
        _ => IngestOutcome::Accepted,
    }
}

#[async_trait]
impl EventBrokerApi for RestBroker {
    async fn register_producer(
        &self,
        ctx: &SecurityContext,
        mode: ProducerMode,
        client_agent: &str,
    ) -> Result<ProducerId, EventBrokerError> {
        // RECONCILE: the wire register accepts only chained/monotonic; a
        // stateless producer is not registered and has no id to return.
        let mode = match mode {
            ProducerMode::Chained => wire::ProducerModeWire::Chained,
            ProducerMode::Monotonic => wire::ProducerModeWire::Monotonic,
            ProducerMode::Stateless => {
                return Err(EventBrokerError::InvalidProducerOptions {
                    detail: "a stateless producer is not registered".to_owned(),
                });
            }
        };
        let body = wire::RegisterProducerWire {
            mode,
            client_agent: client_agent.to_owned(),
        };
        let url = self.url(&format!("{V1}/producers"));
        let resp: wire::RegisterProducerResponseWire = self
            .call_json(ctx, Method::Post, &url, Some(to_value(&body)?))
            .await?;
        Ok(ProducerId(resp.id))
    }

    /// `Ack::Persisted { within }` sends `Prefer: wait=N`: `within` in whole seconds
    /// rounded up, at least 1 and at most the client's
    /// [`with_sync_wait`](RestBroker::with_sync_wait) (30 s by default). `201` reports
    /// `Persisted`, `202` `Accepted` (the wait ended first; the event stays admitted),
    /// `200` `Duplicate`.
    async fn publish(
        &self,
        ctx: &SecurityContext,
        event: &EventV1,
        ack: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        let body = wire::PublishEventWire::try_from(event)?;
        let url = self.url(&format!("{V1}/events"));
        self.send_publish(ctx, &url, to_value(&body)?, ack).await
    }

    async fn publish_batch(
        &self,
        ctx: &SecurityContext,
        events: &[EventV1],
        ack: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        let body = wire::PublishBatchWire {
            events: events
                .iter()
                .map(wire::PublishEventWire::try_from)
                .collect::<Result<_, _>>()?,
        };
        let url = self.url(&format!("{V1}/events:batch"));
        // The wire reports one status for the whole batch, no per-event body:
        // 201 once every admitted event is stored (`Ack::Persisted`), 202 when
        // anything was enqueued, 200 when every event is a duplicate.
        self.send_publish(ctx, &url, to_value(&body)?, ack).await
    }

    async fn get_producer_cursors(
        &self,
        ctx: &SecurityContext,
        producer_id: ProducerId,
    ) -> Result<ProducerCursors, EventBrokerError> {
        let url = self.url(&format!("{V1}/producers/{}/cursors", producer_id.0));
        let resp: wire::ProducerCursorsResponseWire =
            self.call_json(ctx, Method::Get, &url, None).await?;
        Ok(resp.into())
    }

    async fn reset_producer_chain(
        &self,
        ctx: &SecurityContext,
        producer_id: ProducerId,
        scope: ResetScope<'_>,
    ) -> Result<(), EventBrokerError> {
        let body = wire::ResetProducerWire::from_scope(scope);
        let url = self.url(&format!("{V1}/producers/{}:reset", producer_id.0));
        self.call_status(ctx, Method::Post, &url, Some(to_value(&body)?))
            .await?;
        Ok(())
    }

    async fn create_consumer_group(
        &self,
        ctx: &SecurityContext,
        req: CreateConsumerGroupRequest,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        let body = wire::CreateConsumerGroupWire::from_request(req);
        let url = self.url(&format!("{V1}/consumer-groups"));
        let resp: wire::ConsumerGroupWire = self
            .call_json(ctx, Method::Post, &url, Some(to_value(&body)?))
            .await?;
        consumer_group_from_wire(resp)
    }

    async fn get_consumer_group(
        &self,
        ctx: &SecurityContext,
        id: &ConsumerGroupId,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        let url = self.url(&format!("{V1}/consumer-groups/{}", id.to_gts()));
        let resp: wire::ConsumerGroupWire = self.call_json(ctx, Method::Get, &url, None).await?;
        consumer_group_from_wire(resp)
    }

    /// Sends `ids` and `kind` as `$filter`. The broker rejects a `$filter` longer than 8 KiB with
    /// `400` (`FILTER_TOO_LONG`), so one call carries about 100 ids.
    async fn list_consumer_groups(
        &self,
        ctx: &SecurityContext,
        query: ConsumerGroupQuery,
    ) -> Result<Page<ConsumerGroup>, EventBrokerError> {
        let mut params: Vec<(String, String)> = Vec::new();
        if let Some(limit) = query.limit {
            params.push(("limit".to_owned(), limit.to_string()));
        }
        if let Some(cursor) = query.cursor {
            params.push(("cursor".to_owned(), cursor));
        }
        // The documented filterable fields: `id` (eq/in) and `kind` (eq).
        let mut filters = Vec::new();
        let ids: Vec<String> = query.ids.iter().map(|id| id.to_gts()).collect();
        if let Some(filter) = id_filter("id", &ids) {
            filters.push(filter);
        }
        if let Some(kind) = query.kind {
            let token = wire::ConsumerGroupKindWire::from(kind).as_str();
            filters.push(format!("kind eq '{token}'"));
        }
        if !filters.is_empty() {
            params.push(("$filter".to_owned(), filters.join(" and ")));
        }
        let qs = serde_html_form::to_string(&params).unwrap_or_default();
        let url = if qs.is_empty() {
            self.url(&format!("{V1}/consumer-groups"))
        } else {
            self.url(&format!("{V1}/consumer-groups?{qs}"))
        };
        let page: wire::PageWire<wire::ConsumerGroupWire> =
            self.call_json(ctx, Method::Get, &url, None).await?;
        page_from_wire(page, consumer_group_from_wire)
    }

    async fn delete_consumer_group(
        &self,
        ctx: &SecurityContext,
        id: &ConsumerGroupId,
    ) -> Result<(), EventBrokerError> {
        let url = self.url(&format!("{V1}/consumer-groups/{}", id.to_gts()));
        self.call_status(ctx, Method::Delete, &url, None).await?;
        Ok(())
    }

    async fn join(
        &self,
        ctx: &SecurityContext,
        req: JoinRequest,
    ) -> Result<SubscriptionAssignment, EventBrokerError> {
        let body = wire::JoinSubscriptionWire {
            consumer_group: req.consumer_group.to_gts(),
            client_agent: req.client_agent,
            interests: req.interests.iter().map(interest_to_wire).collect(),
            session_timeout: req
                .session_timeout
                .map(|d| toolkit_utils::iso8601_duration::Iso8601Duration::from(d).to_string()),
        };
        let url = self.url(&format!("{V1}/subscriptions"));
        let resp: wire::JoinSubscriptionResponseWire = self
            .call_json(ctx, Method::Post, &url, Some(to_value(&body)?))
            .await?;
        SubscriptionAssignment::try_from(resp)
    }

    async fn get_subscription(
        &self,
        ctx: &SecurityContext,
        id: SubscriptionId,
    ) -> Result<Subscription, EventBrokerError> {
        let url = self.url(&format!("{V1}/subscriptions/{id}"));
        let resp: wire::SubscriptionWire = self.call_json(ctx, Method::Get, &url, None).await?;
        subscription_from_wire(resp)
    }

    async fn list_subscriptions(
        &self,
        ctx: &SecurityContext,
    ) -> Result<Vec<Subscription>, EventBrokerError> {
        let wires: Vec<wire::SubscriptionWire> =
            self.list_all(ctx, &format!("{V1}/subscriptions")).await?;
        wires.into_iter().map(subscription_from_wire).collect()
    }

    async fn leave(
        &self,
        ctx: &SecurityContext,
        id: SubscriptionId,
    ) -> Result<(), EventBrokerError> {
        let url = self.url(&format!("{V1}/subscriptions/{id}"));
        self.call_status(ctx, Method::Delete, &url, None).await?;
        Ok(())
    }

    async fn stream(
        &self,
        ctx: &SecurityContext,
        id: SubscriptionId,
    ) -> Result<crate::api::FrameStream, EventBrokerError> {
        stream::open(self, ctx, id).await
    }

    async fn seek(
        &self,
        ctx: &SecurityContext,
        id: SubscriptionId,
        topology_version: i64,
        positions: &[SeekPosition],
    ) -> Result<Vec<SeekResult>, EventBrokerError> {
        let body = wire::SeekSubscriptionWire::new(topology_version, positions);
        let url = self.url(&format!("{V1}/subscriptions/{id}:seek"));
        let resolved: wire::SeekResponseWire = self
            .call_json(ctx, Method::Post, &url, Some(to_value(&body)?))
            .await?;
        resolved.into_results()
    }

    /// Sends `ids` as `$filter`. The broker rejects a `$filter` longer than 8 KiB with
    /// `400` (`FILTER_TOO_LONG`), so one call carries about 100 ids.
    async fn list_topics(
        &self,
        ctx: &SecurityContext,
        query: TopicQuery,
    ) -> Result<Page<Topic>, EventBrokerError> {
        let mut params: Vec<(String, String)> = Vec::new();
        if let Some(limit) = query.limit {
            params.push(("limit".to_owned(), limit.to_string()));
        }
        if let Some(cursor) = query.cursor {
            params.push(("cursor".to_owned(), cursor));
        }
        // The documented filterable field: `id` (eq/in).
        let filter = id_filter("id", &query.ids);
        if let Some(filter) = filter {
            params.push(("$filter".to_owned(), filter));
        }
        let qs = serde_html_form::to_string(&params).unwrap_or_default();
        let url = if qs.is_empty() {
            self.url(&format!("{V1}/topics"))
        } else {
            self.url(&format!("{V1}/topics?{qs}"))
        };
        let page: wire::PageWire<wire::TopicWire> =
            self.call_json(ctx, Method::Get, &url, None).await?;
        page_from_wire(page, topic_from_wire)
    }

    async fn list_topic_segments(
        &self,
        ctx: &SecurityContext,
        topic: &str,
        partition: u32,
        range: PartitionRange,
    ) -> Result<TopicSegment, EventBrokerError> {
        let mut params: Vec<(String, String)> = vec![
            ("topic".to_owned(), topic.to_owned()),
            ("partition".to_owned(), partition.to_string()),
        ];
        if let Some(start) = range.start_offset {
            params.push(("start_offset".to_owned(), start.as_i64().to_string()));
        }
        if let Some(end) = range.end_offset {
            params.push(("end_offset".to_owned(), end.as_i64().to_string()));
        }
        params.push(("limit".to_owned(), range.limit.to_string()));
        let qs = serde_html_form::to_string(&params).unwrap_or_default();
        let url = self.url(&format!("{V1}/topics/segments?{qs}"));
        // The wire response is a single manifest object (one per
        // `(topic, partition)`), not a page - see `docs/openapi.yaml`.
        let m: wire::TopicSegmentsResponseWire =
            self.call_json(ctx, Method::Get, &url, None).await?;
        Ok(TopicSegment {
            topic: m.topic,
            partition: u32::try_from(m.partition).unwrap_or_default(),
            start_sequence: Sequence::assigned(m.start_sequence),
            end_sequence: Sequence::assigned(m.end_sequence),
            start_time: m.start_time,
            end_time: m.end_time,
            segments: m.segments,
        })
    }

    /// Sends `ids` and `topics` as one `$filter`. The broker rejects a `$filter`
    /// longer than 8 KiB with `400` (`FILTER_TOO_LONG`), so one call carries
    /// about 100 ids or topics.
    async fn list_event_types(
        &self,
        ctx: &SecurityContext,
        query: EventTypeQuery,
    ) -> Result<Page<EventType>, EventBrokerError> {
        let mut params: Vec<(String, String)> = Vec::new();
        if let Some(limit) = query.limit {
            params.push(("limit".to_owned(), limit.to_string()));
        }
        if let Some(cursor) = query.cursor {
            params.push(("cursor".to_owned(), cursor));
        }
        // The documented filterable fields: `id` and `topic` (both eq/in).
        let mut filters = Vec::new();
        if let Some(filter) = id_filter("id", &query.ids) {
            filters.push(filter);
        }
        if let Some(filter) = id_filter("topic", &query.topics) {
            filters.push(filter);
        }
        if !filters.is_empty() {
            params.push(("$filter".to_owned(), filters.join(" and ")));
        }
        let qs = serde_html_form::to_string(&params).unwrap_or_default();
        let url = if qs.is_empty() {
            self.url(&format!("{V1}/event-types"))
        } else {
            self.url(&format!("{V1}/event-types?{qs}"))
        };
        let page: wire::PageWire<wire::EventTypeWire> =
            self.call_json(ctx, Method::Get, &url, None).await?;
        page_from_wire(page, event_type_from_wire)
    }
}

#[cfg(test)]
mod tests;

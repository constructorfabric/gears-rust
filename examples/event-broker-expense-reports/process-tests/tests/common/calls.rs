//! A user's calls to the running broker, behind [`super`].

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::broker::RunningBroker;
use super::secrets::{json_body, redact};
use super::sse::SseFrames;

/// The bound on each request to the running broker with its body, each SSE
/// frame and each wait for an event on a stream.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";

/// The example topic's partitions: the committed `event-broker.yaml` names no
/// count, so the broker gives it its built-in 8.
const PARTITIONS: u32 = 8;

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";

/// The calls a test makes to the running broker as a user: a publish, and
/// a read of one event type from the earliest offset, each within
/// [`REQUEST_BOUND`].
pub struct BrokerCalls<'a> {
    broker: &'a RunningBroker,
    client: reqwest::Client,
    /// A stream outlives any total timeout; each read waits at most the bound.
    stream_client: reqwest::Client,
}

impl<'a> BrokerCalls<'a> {
    pub fn new(broker: &'a RunningBroker) -> Self {
        Self {
            broker,
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the HTTP client: {error}")),
            stream_client: reqwest::Client::builder()
                .read_timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the stream client: {error}")),
        }
    }

    /// `POST /event-broker/v1/events` as `token`: its status and its body as
    /// redacted text (a stored publish answers 202 with an empty body).
    pub async fn publish(&self, token: &str, event: &Value) -> (StatusCode, String) {
        let response = self
            .client
            .post(self.broker.url("/event-broker/v1/events"))
            .bearer_auth(token)
            .json(event)
            .send()
            .await
            .unwrap_or_else(|error| panic!("publish: {error}"));
        let status = response.status();
        let body = response
            .text()
            .await
            .unwrap_or_else(|error| panic!("read the publish answer: {error}"));
        (status, redact(&body))
    }

    /// Joins a new anonymous group as `token` for `event_type` in tenant A
    /// with `ownership_filter`, seeks every partition to `earliest` and opens
    /// the event stream, past its topology frame.
    pub async fn read_from_earliest(
        &self,
        token: &str,
        event_type: &str,
        ownership_filter: &str,
    ) -> SseFrames {
        let group = self
            .send(
                self.client
                    .post(self.broker.url("/event-broker/v1/consumer-groups"))
                    .bearer_auth(token)
                    .json(&json!({ "client_agent": "process-tests" })),
            )
            .await;
        let (StatusCode::CREATED, Some(Value::String(group_id))) =
            (group.0, group.1.as_ref().map(|body| body["id"].clone()))
        else {
            panic!("create a group: {group:?}");
        };
        let join = self
            .send(
                self.client
                    .post(self.broker.url("/event-broker/v1/subscriptions"))
                    .bearer_auth(token)
                    .json(&json!({
                        "consumer_group": group_id,
                        "client_agent": "process-tests",
                        "interests": [{
                            "topic": TOPIC,
                            "subject_tenant": TENANT_A,
                            "ownership_filter": ownership_filter,
                            "types": [event_type],
                        }],
                    })),
            )
            .await;
        let (StatusCode::CREATED, Some(Value::String(subscription_id))) =
            (join.0, join.1.as_ref().map(|body| body["id"].clone()))
        else {
            panic!("join the group: {join:?}");
        };
        let earliest: Vec<_> = (0..PARTITIONS)
            .map(|partition| json!({ "partition": partition, "value": "earliest" }))
            .collect();
        let seek = self
            .send(
                self.client
                    .post(self.broker.url(&format!(
                        "/event-broker/v1/subscriptions/{subscription_id}:seek"
                    )))
                    .bearer_auth(token)
                    .json(&json!({ "topology_version": 1, "positions": { TOPIC: earliest } })),
            )
            .await;
        assert_eq!(seek.0, StatusCode::OK, "seek: {seek:?}");
        let mut frames = SseFrames::open(
            self.stream_client
                .get(self.broker.url(&format!(
                    "/event-broker/v1/events:sse?subscription={subscription_id}"
                )))
                .bearer_auth(token),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(frames.status(), StatusCode::OK);
        let (kind, _) = frames.next(REQUEST_BOUND).await;
        assert_eq!(kind, "topology");
        frames
    }

    /// Sends `request` and reads its status and JSON body ([`json_body`]).
    async fn send(&self, request: reqwest::RequestBuilder) -> (StatusCode, Option<Value>) {
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the broker: {error}"));
        (response.status(), json_body(response).await)
    }
}

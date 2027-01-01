use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::StatusCode;
use oagw_sdk::{Body, ServiceGatewayClientV1};
use serde_json::{Value, json};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::chat_completions::{
    ANSWER_LIMIT, ChatCompletionsModel, ChatCompletionsSettings, InvalidUpstreamAlias,
};
use crate::domain::model_client::{
    AnswerKind, Message, ModelClient, ModelError, ModelOutput, ModelRequest, ToolCall, ToolSpec,
    Usage,
};
use crate::test_support::context_in;

const TOOL_CALLS: &str = include_str!("fixtures/chat_tool_calls.json");
const STRUCTURED: &str = include_str!("fixtures/chat_structured.json");
const CONTENT_FILTER: &str = include_str!("fixtures/chat_content_filter.json");
const PROMPT_MARKER: &str = "1. work_history: Acme, teacher";
const SUBJECT: Uuid = Uuid::from_u128(0x5b1e_c7a0_0000_4000_8000_0000_0000_0001);

#[resource_error("gts.cf.core.oagw.proxy.v1~")]
struct ProxyError;

#[derive(Default)]
struct Sent {
    uri: String,
    body: Value,
}

type Failure = fn() -> CanonicalError;

enum Answer {
    Http(StatusCode, String),
    BrokenBody(StatusCode),
    Failure(Failure),
    Never,
}

struct FakeGateway {
    answer: Answer,
    sent: Mutex<Sent>,
}

impl FakeGateway {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            sent: Mutex::default(),
        })
    }

    fn answering(status: StatusCode, body: &str) -> Arc<Self> {
        Self::new(Answer::Http(status, body.to_owned()))
    }

    fn failing(failure: Failure) -> Arc<Self> {
        Self::new(Answer::Failure(failure))
    }
}

#[async_trait]
impl ServiceGatewayClientV1 for FakeGateway {
    async fn create_upstream(
        &self,
        _: SecurityContext,
        _: oagw_sdk::CreateUpstreamRequest,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn get_upstream(
        &self,
        _: SecurityContext,
        _: Uuid,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn get_upstream_by_alias(
        &self,
        _: SecurityContext,
        _: &str,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn list_upstreams(
        &self,
        _: SecurityContext,
        _: &oagw_sdk::ListQuery,
    ) -> Result<Vec<oagw_sdk::Upstream>, CanonicalError> {
        unimplemented!()
    }
    async fn update_upstream(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: oagw_sdk::UpdateUpstreamRequest,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn delete_upstream(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: Option<oagw_sdk::Revision>,
    ) -> Result<(), CanonicalError> {
        unimplemented!()
    }
    async fn create_route(
        &self,
        _: SecurityContext,
        _: oagw_sdk::CreateRouteRequest,
    ) -> Result<oagw_sdk::Route, CanonicalError> {
        unimplemented!()
    }
    async fn get_route(
        &self,
        _: SecurityContext,
        _: Uuid,
    ) -> Result<oagw_sdk::Route, CanonicalError> {
        unimplemented!()
    }
    async fn list_routes(
        &self,
        _: SecurityContext,
        _: Option<Uuid>,
        _: &oagw_sdk::ListQuery,
    ) -> Result<Vec<oagw_sdk::Route>, CanonicalError> {
        unimplemented!()
    }
    async fn update_route(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: oagw_sdk::UpdateRouteRequest,
    ) -> Result<oagw_sdk::Route, CanonicalError> {
        unimplemented!()
    }
    async fn delete_route(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: Option<oagw_sdk::Revision>,
    ) -> Result<(), CanonicalError> {
        unimplemented!()
    }
    async fn resolve_proxy_target(
        &self,
        _: SecurityContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<oagw_sdk::ResolvedTarget, CanonicalError> {
        unimplemented!()
    }
    async fn proxy_request(
        &self,
        _: SecurityContext,
        request: http::Request<Body>,
    ) -> Result<http::Response<Body>, CanonicalError> {
        let uri = request.uri().to_string();
        let bytes = request
            .into_body()
            .into_bytes()
            .await
            .expect("request body");
        *self.sent.lock().expect("lock") = Sent {
            uri,
            body: serde_json::from_slice(&bytes).expect("a JSON request"),
        };
        match &self.answer {
            Answer::Http(status, body) => Ok(http::Response::builder()
                .status(*status)
                .body(Body::Bytes(Bytes::from(body.clone())))
                .expect("response")),
            Answer::BrokenBody(status) => Ok(http::Response::builder()
                .status(*status)
                .body(Body::Stream(Box::pin(futures::stream::once(async {
                    Err("connection reset".into())
                }))))
                .expect("response")),
            Answer::Failure(failure) => Err(failure()),
            Answer::Never => std::future::pending().await,
        }
    }
}

fn settings(upstream_alias: &str) -> ChatCompletionsSettings {
    ChatCompletionsSettings {
        upstream_alias: upstream_alias.to_owned(),
        model: "fact-planner".to_owned(),
        timeout: Duration::from_millis(200),
    }
}

fn model_behind(gateway: Arc<FakeGateway>) -> ChatCompletionsModel {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn ServiceGatewayClientV1>(gateway);
    ChatCompletionsModel::new(hub, settings("llm.example")).expect("a valid alias")
}

fn context() -> SecurityContext {
    context_in(Uuid::new_v4())
}

fn planner_request() -> ModelRequest {
    ModelRequest {
        messages: vec![
            Message::System("Decide how the record changes the profile.".to_owned()),
            Message::User(PROMPT_MARKER.to_owned()),
            Message::Assistant {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "replace".to_owned(),
                    arguments: json!({ "value_number": 1 }),
                }],
            },
            Message::ToolResult {
                call_id: "call_1".to_owned(),
                content: "replaced value 1".to_owned(),
            },
        ],
        tools: vec![ToolSpec {
            name: "add".to_owned(),
            description: "Add a fact.".to_owned(),
            parameters: json!({ "type": "object", "properties": { "property": { "type": "string" } } }),
        }],
        answer: AnswerKind::Text,
        max_output_tokens: Some(512),
        subject_id: SUBJECT,
    }
}

fn verdict_request() -> ModelRequest {
    ModelRequest {
        messages: vec![Message::User("Check the values.".to_owned())],
        tools: vec![],
        answer: AnswerKind::Structured {
            name: "verdict".to_owned(),
            schema: json!({
                "type": "object",
                "properties": { "verdict": { "type": "string" }, "kind": { "type": "string" } },
                "required": ["verdict", "kind"],
                "additionalProperties": false,
            }),
        },
        max_output_tokens: None,
        subject_id: SUBJECT,
    }
}

fn answer(message: &Value, finish_reason: &str) -> String {
    json!({
        "choices": [{ "message": message, "finish_reason": finish_reason }],
        "usage": { "prompt_tokens": 40, "completion_tokens": 5 },
    })
    .to_string()
}

async fn complete(
    body: &str,
    request: &ModelRequest,
) -> Result<crate::domain::model_client::ModelResponse, ModelError> {
    model_behind(FakeGateway::answering(StatusCode::OK, body))
        .complete(&context(), request)
        .await
}

#[tokio::test]
async fn the_request_goes_to_the_upstream_in_chat_completions_form() {
    let gateway = FakeGateway::answering(StatusCode::OK, TOOL_CALLS);
    model_behind(gateway.clone())
        .complete(&context(), &planner_request())
        .await
        .expect("an answer");

    let sent = gateway.sent.lock().expect("lock");
    assert_eq!(sent.uri, "/llm.example");
    assert_eq!(
        sent.body,
        json!({
            "model": "fact-planner",
            "messages": [
                { "role": "system", "content": "Decide how the record changes the profile." },
                { "role": "user", "content": PROMPT_MARKER },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "replace", "arguments": "{\"value_number\":1}" },
                    }],
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "replaced value 1" },
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "add",
                    "description": "Add a fact.",
                    "parameters": { "type": "object", "properties": { "property": { "type": "string" } } },
                },
            }],
            "max_completion_tokens": 512,
            "user": SUBJECT.to_string(),
        })
    );
}

#[tokio::test]
async fn a_structured_answer_asks_for_a_json_schema() {
    let gateway = FakeGateway::answering(StatusCode::OK, STRUCTURED);
    model_behind(gateway.clone())
        .complete(&context(), &verdict_request())
        .await
        .expect("an answer");

    let sent = gateway.sent.lock().expect("lock");
    assert_eq!(
        sent.body["response_format"],
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": "verdict",
                "schema": {
                    "type": "object",
                    "properties": { "verdict": { "type": "string" }, "kind": { "type": "string" } },
                    "required": ["verdict", "kind"],
                    "additionalProperties": false,
                },
                "strict": true,
            },
        })
    );
    assert!(sent.body.get("tools").is_none());
    assert!(sent.body.get("max_completion_tokens").is_none());
}

#[tokio::test]
async fn tool_calls_come_back_with_parsed_arguments_and_usage() {
    let answer = complete(TOOL_CALLS, &planner_request())
        .await
        .expect("an answer");

    assert_eq!(
        answer.output,
        ModelOutput::ToolCalls(vec![
            ToolCall {
                id: "call_Qm2xY7nR4tVb8kLs1pZc0dEf".to_owned(),
                name: "replace".to_owned(),
                arguments: json!({
                    "value_number": 1,
                    "value": { "work_history": { "organization": "Acme", "title": "School principal" } },
                }),
            },
            ToolCall {
                id: "call_Hj5wK2mN9pRt3vXy6aBc4dFg".to_owned(),
                name: "add".to_owned(),
                arguments: json!({ "property": "skills", "value": { "name": "Curriculum design" } }),
            },
        ])
    );
    assert_eq!(
        answer.usage,
        Some(Usage {
            input_tokens: 1843,
            output_tokens: 96,
        })
    );
}

#[tokio::test]
async fn a_structured_answer_comes_back_as_json() {
    let answer = complete(STRUCTURED, &verdict_request())
        .await
        .expect("an answer");

    assert_eq!(
        answer.output,
        ModelOutput::Structured(json!({ "verdict": "allow", "kind": "health" }))
    );
}

#[tokio::test]
async fn a_text_answer_comes_back_as_text() {
    let body = answer(
        &json!({ "content": "Nothing changed.", "tool_calls": null }),
        "stop",
    );

    let answer = complete(&body, &planner_request())
        .await
        .expect("an answer");

    assert_eq!(
        answer.output,
        ModelOutput::Text("Nothing changed.".to_owned())
    );
}

#[tokio::test]
async fn an_answer_without_usage_reports_no_usage() {
    let body =
        json!({ "choices": [{ "message": { "content": "Done." }, "finish_reason": "stop" }] })
            .to_string();

    let answer = complete(&body, &planner_request())
        .await
        .expect("an answer");

    assert_eq!(answer.usage, None);
}

#[tokio::test]
async fn an_unusable_answer_is_rejected_with_its_reason() {
    let refused = || ModelError::Refused("the model declined to answer".to_owned());
    let bad = |reason: &str| ModelError::BadAnswer(reason.to_owned());
    let cases = [
        (CONTENT_FILTER.to_owned(), planner_request(), refused()),
        (
            answer(
                &json!({ "content": null, "refusal": "I can't help with that." }),
                "stop",
            ),
            planner_request(),
            refused(),
        ),
        (
            answer(&json!({ "content": "Half an ans" }), "length"),
            planner_request(),
            bad("the answer was cut off at its token limit"),
        ),
        (
            json!({ "choices": [] }).to_string(),
            planner_request(),
            bad("no choice in the answer"),
        ),
        (
            answer(&json!({ "content": null }), "stop"),
            planner_request(),
            bad("the answer has no content"),
        ),
        (
            answer(&json!({ "content": "  " }), "stop"),
            planner_request(),
            bad("the answer has no content"),
        ),
        (
            "not json".to_owned(),
            planner_request(),
            bad("not a chat completion"),
        ),
        (
            answer(
                &json!({ "content": null, "tool_calls": [{ "id": "c", "function": { "name": "add", "arguments": "{oops" } }] }),
                "tool_calls",
            ),
            planner_request(),
            bad("the arguments of tool call 0 are not JSON"),
        ),
        (
            answer(&json!({ "content": "verdict: allow" }), "stop"),
            verdict_request(),
            bad("the structured answer is not JSON"),
        ),
        (
            answer(
                &json!({ "content": "{\"verdict\":false,\"kind\":\"health\"}" }),
                "stop",
            ),
            verdict_request(),
            bad("the structured answer does not match its schema"),
        ),
        (
            "x".repeat(ANSWER_LIMIT + 1),
            planner_request(),
            bad("the answer is larger than its limit"),
        ),
    ];

    for (body, request, expected) in cases {
        assert_eq!(complete(&body, &request).await, Err(expected), "{body}");
    }
}

#[tokio::test]
async fn an_http_failure_maps_to_unavailable_or_refused() {
    let cases = [
        (
            StatusCode::TOO_MANY_REQUESTS,
            ModelError::Unavailable("HTTP 429 Too Many Requests".to_owned()),
        ),
        (
            StatusCode::BAD_GATEWAY,
            ModelError::Unavailable("HTTP 502 Bad Gateway".to_owned()),
        ),
        (
            StatusCode::BAD_REQUEST,
            ModelError::Refused("HTTP 400 Bad Request".to_owned()),
        ),
    ];

    for (status, expected) in cases {
        let got = model_behind(FakeGateway::answering(status, "{}"))
            .complete(&context(), &planner_request())
            .await;
        assert_eq!(got, Err(expected), "{status}");
    }
}

#[tokio::test]
async fn an_oagw_failure_maps_by_its_kind_and_names_only_the_kind() {
    let cases: [(Failure, ModelError); 4] = [
        (
            || ProxyError::deadline_exceeded("too slow").create(),
            ModelError::Timeout,
        ),
        (
            || CanonicalError::service_unavailable().create(),
            ModelError::Unavailable("OAGW Unavailable".to_owned()),
        ),
        (
            || {
                ProxyError::resource_exhausted("too many requests")
                    .with_quota_violation("proxy", "rate limit")
                    .create()
            },
            ModelError::Unavailable("OAGW RateLimited".to_owned()),
        ),
        (
            || {
                ProxyError::permission_denied()
                    .with_reason("NOT_ENTITLED")
                    .create()
            },
            ModelError::Refused("OAGW PermissionDenied".to_owned()),
        ),
    ];

    for (failure, expected) in cases {
        let got = model_behind(FakeGateway::failing(failure))
            .complete(&context(), &planner_request())
            .await;
        assert_eq!(got, Err(expected));
    }
}

/// SREF-SDK-008: an `X-OAGW-Secret-Ref` rejection (`InvalidSecretRef`, each
/// code) maps to a refusal that names only the kind.
#[tokio::test]
async fn an_invalid_secret_ref_is_a_refusal() {
    let failures: [Failure; 3] = [
        || {
            ProxyError::invalid_argument()
                .with_field_violation(
                    oagw_sdk::SECRET_REF_HEADER,
                    "bad",
                    oagw_sdk::field::INVALID_SECRET_REF,
                )
                .create()
        },
        || {
            ProxyError::invalid_argument()
                .with_field_violation(
                    oagw_sdk::SECRET_REF_HEADER,
                    "not here",
                    oagw_sdk::field::SECRET_REF_NOT_ALLOWED,
                )
                .create()
        },
        || {
            ProxyError::invalid_argument()
                .with_field_violation(
                    oagw_sdk::SECRET_REF_HEADER,
                    "send one",
                    oagw_sdk::field::SECRET_REF_REQUIRED,
                )
                .create()
        },
    ];
    for failure in failures {
        let got = model_behind(FakeGateway::failing(failure))
            .complete(&context(), &planner_request())
            .await;
        assert_eq!(
            got,
            Err(ModelError::Refused("OAGW InvalidSecretRef".to_owned()))
        );
    }
}

#[tokio::test]
async fn an_empty_refusal_is_no_refusal() {
    let body = answer(&json!({ "content": "Done.", "refusal": "" }), "stop");

    let answer = complete(&body, &planner_request())
        .await
        .expect("an answer");

    assert_eq!(answer.output, ModelOutput::Text("Done.".to_owned()));
}

#[tokio::test]
async fn the_status_is_read_before_the_body() {
    let cases = [
        (
            StatusCode::BAD_GATEWAY,
            ModelError::Unavailable("HTTP 502 Bad Gateway".to_owned()),
        ),
        (
            StatusCode::OK,
            ModelError::Unavailable("the answer could not be read".to_owned()),
        ),
    ];

    for (status, expected) in cases {
        let got = model_behind(FakeGateway::new(Answer::BrokenBody(status)))
            .complete(&context(), &planner_request())
            .await;
        assert_eq!(got, Err(expected), "{status}");
    }
}

#[tokio::test]
async fn a_request_that_cannot_be_built_is_never_sent() {
    let mut with_tools = verdict_request();
    with_tools.tools = planner_request().tools;
    let mut bad_schema = verdict_request();
    bad_schema.answer = AnswerKind::Structured {
        name: "verdict".to_owned(),
        schema: json!({ "type": "no such type" }),
    };
    let cases = [
        (with_tools, "tools with a structured answer"),
        (bad_schema, "the answer schema does not compile"),
    ];

    for (request, reason) in cases {
        let gateway = FakeGateway::answering(StatusCode::OK, STRUCTURED);
        let got = model_behind(gateway.clone())
            .complete(&context(), &request)
            .await;
        assert_eq!(got, Err(ModelError::InvalidRequest(reason.to_owned())));
        assert!(gateway.sent.lock().expect("lock").uri.is_empty());
    }
}

#[test]
fn an_alias_that_is_not_one_plain_path_segment_is_rejected() {
    for alias in ["", "a/b", "a?x=1", "a#b", "a b", "a\tb"] {
        let got = ChatCompletionsModel::new(Arc::new(ClientHub::new()), settings(alias));
        assert_eq!(
            got.map(|_| ()),
            Err(InvalidUpstreamAlias(alias.to_owned())),
            "{alias:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_model_times_out() {
    let error = model_behind(FakeGateway::new(Answer::Never))
        .complete(&context(), &verdict_request())
        .await
        .expect_err("too slow");

    assert_eq!(error, ModelError::Timeout);
}

#[tokio::test]
async fn without_an_oagw_client_the_model_is_unavailable() {
    let model = ChatCompletionsModel::new(Arc::new(ClientHub::new()), settings("llm.example"))
        .expect("a valid alias");

    let error = model
        .complete(&context(), &verdict_request())
        .await
        .expect_err("no gateway");

    assert_eq!(
        error,
        ModelError::Unavailable("no OAGW client in ClientHub".to_owned())
    );
}

#[tokio::test]
async fn an_error_never_repeats_the_prompt_the_answer_or_the_gateway_detail() {
    let gateway_detail = model_behind(FakeGateway::failing(|| {
        CanonicalError::internal(format!("upstream rejected: {PROMPT_MARKER}")).create()
    }))
    .complete(&context(), &planner_request())
    .await;
    let wrong_type = complete(
        &json!({ "choices": [], "usage": { "prompt_tokens": PROMPT_MARKER, "completion_tokens": 1 } }).to_string(),
        &planner_request(),
    )
    .await;
    let bad_arguments = complete(
        &answer(
            &json!({ "content": null, "tool_calls": [{ "id": "c", "function": { "name": PROMPT_MARKER, "arguments": PROMPT_MARKER } }] }),
            "tool_calls",
        ),
        &planner_request(),
    )
    .await;

    for got in [gateway_detail, wrong_type, bad_arguments] {
        let text = got.expect_err("a failure").to_string();
        assert!(!text.contains(PROMPT_MARKER), "{text}");
    }
}

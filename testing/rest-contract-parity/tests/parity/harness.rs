//! Runs one request through both forms of a projection:
//!
//! ```text
//! request → routes of the form → client of the form → recording backend
//! ```
//!
//! The routes and the client of a form are thus checked together: the backend
//! sees what the client sent, and the caller sees what the routes answered.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use toolkit::api::{OpenApiInfo, OpenApiRegistry, OpenApiRegistryImpl};
use toolkit_contract::ir::binding::HttpBindingIr;
use toolkit_contract::runtime::config::{ClientConfig, InternalTokenProvider, RetryConfig};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::sample::{Sampler, UUID};

/// How often a client tries a call that it may retry.
pub const ATTEMPTS: u32 = 3;
const BODY_LIMIT: usize = 1 << 20;

/// What the backend answers.
#[derive(Clone)]
pub struct Reply {
    /// HTTP status.
    pub status: u16,
    /// Header names and values.
    pub headers: Vec<(&'static str, &'static str)>,
    /// The body as text.
    pub body: String,
    /// How long the backend waits first.
    pub delay: Duration,
}

impl Reply {
    /// A JSON body, sent at once.
    pub fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json")],
            body: body.to_string(),
            delay: Duration::ZERO,
        }
    }
}

/// One HTTP message, without what differs between two runs of the same call.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Method and URI, or the status.
    pub line: String,
    /// Headers by lowercase name.
    pub headers: BTreeMap<String, String>,
    /// The body as text.
    pub body: String,
}

impl Message {
    async fn new(line: String, headers: &http::HeaderMap, body: Body) -> Self {
        let headers = headers
            .iter()
            .filter(|(name, _)| !["host", "traceparent", "date"].contains(&name.as_str()))
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        let body = to_bytes(body, BODY_LIMIT).await.unwrap();
        Self {
            line,
            headers,
            body: String::from_utf8(body.to_vec()).unwrap(),
        }
    }
}

struct Script {
    reply: Mutex<Reply>,
    seen: Mutex<Vec<Message>>,
}

async fn backend(State(script): State<Arc<Script>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let line = format!("{} {}", parts.method, parts.uri);
    let message = Message::new(line, &parts.headers, body).await;
    script.seen.lock().push(message);

    let reply = script.reply.lock().clone();
    tokio::time::sleep(reply.delay).await;
    let mut response = Response::builder().status(reply.status);
    for (name, value) in reply.headers {
        response = response.header(name, value);
    }
    response.body(Body::from(reply.body)).unwrap()
}

/// The routes of one form, wired to the client of the same form.
pub struct Form {
    router: Router,
    script: Arc<Script>,
    /// The document that the routes published.
    pub openapi: Value,
    /// The HTTP binding of the projection.
    pub binding: Value,
}

/// What a call did: the attempts that reached the backend, and the answer.
#[derive(Debug, PartialEq)]
pub struct Outcome {
    /// Requests to the backend, in order.
    pub attempts: Vec<Message>,
    /// What the caller of the routes got.
    pub answer: Message,
}

impl Form {
    /// `register` builds the client from the configuration and registers the
    /// routes over it.
    pub async fn new(
        timeout: Duration,
        binding: &HttpBindingIr,
        register: impl FnOnce(ClientConfig, Router, &dyn OpenApiRegistry) -> Router,
    ) -> Self {
        let script = Arc::new(Script {
            reply: Mutex::new(Reply::json(200, &Value::Null)),
            seen: Mutex::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(backend)
            .with_state(Arc::clone(&script));
        tokio::spawn(async move { axum::serve(listener, app).await });

        let config = ClientConfig::new(format!("http://{address}"))
            .with_timeout(timeout)
            .with_retry(RetryConfig {
                max_attempts: ATTEMPTS,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(2),
                multiplier: 1.0,
            })
            .with_internal_token_provider(InternalTokenProvider::from_token(
                "internal-token".to_owned().into(),
            ));
        let openapi = OpenApiRegistryImpl::new();
        let router = register(config, Router::new(), &openapi)
            .layer(axum::Extension(caller()))
            .layer(axum::Extension(PlatformSecurityContext::outbound_marker()));
        let document = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
        Self {
            router,
            script,
            openapi: serde_json::to_value(document).unwrap(),
            binding: serde_json::to_value(binding).unwrap(),
        }
    }

    /// Sends `call` to the routes while the backend answers with `reply`.
    pub async fn call(&self, call: &Call, reply: &Reply) -> Outcome {
        *self.script.reply.lock() = reply.clone();
        self.script.seen.lock().clear();
        let mut request = http::Request::builder()
            .method(call.method.as_str())
            .uri(&call.uri);
        if let Some(content_type) = &call.content_type {
            request = request.header("content-type", content_type);
        }
        let request = request.body(Body::from(call.body.clone())).unwrap();
        let (parts, body) = self
            .router
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .into_parts();
        let answer = Message::new(parts.status.to_string(), &parts.headers, body).await;
        Outcome {
            attempts: self.script.seen.lock().clone(),
            answer,
        }
    }
}

/// The tenant-plane caller whose bearer token the clients forward.
fn caller() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
        .bearer_token("caller-token".to_owned())
        .build()
        .unwrap()
}

/// A request to one operation.
#[derive(Debug, Clone)]
pub struct Call {
    /// HTTP method.
    pub method: String,
    /// Path and query.
    pub uri: String,
    /// `None` for a call without a body.
    pub content_type: Option<String>,
    /// The body as text, empty for a call without one.
    pub body: String,
}

/// One operation of a document, with a request it accepts and a response its
/// client decodes.
pub struct Operation {
    /// `METHOD path`, for messages.
    pub name: String,
    /// The path template, to find the method in the binding.
    pub path: String,
    /// A request that the routes accept.
    pub call: Call,
    /// A body that the client decodes.
    pub response: Value,
}

/// The operations of `document`. `overrides` replaces samples as in
/// [`Sampler`].
pub fn operations(document: &Value, overrides: &[(&'static str, Value)]) -> Vec<Operation> {
    let sampler = Sampler {
        document,
        overrides,
    };
    let mut operations = Vec::new();
    for (path, item) in document["paths"].as_object().unwrap() {
        for (verb, operation) in item.as_object().unwrap() {
            let method = verb.to_uppercase();
            let mut uri = path.clone();
            for parameter in operation["parameters"].as_array().into_iter().flatten() {
                if parameter["in"] == "path" {
                    let name = parameter["name"].as_str().unwrap();
                    uri = uri.replace(&format!("{{{name}}}"), UUID);
                }
            }
            let request = &operation["requestBody"]["content"]["application/json"]["schema"];
            let has_body = !request.is_null();
            let success = &operation["responses"]["200"]["content"]["application/json"]["schema"];
            operations.push(Operation {
                name: format!("{method} {path}"),
                path: path.clone(),
                call: Call {
                    method,
                    uri,
                    content_type: has_body.then(|| "application/json".to_owned()),
                    body: if has_body {
                        sampler.sample(request).to_string()
                    } else {
                        String::new()
                    },
                },
                response: if success.is_null() {
                    Value::Null
                } else {
                    sampler.sample(success)
                },
            });
        }
    }
    operations
}

/// The two forms of one projection.
pub struct Pair {
    /// Declared with `rest_contract`, or written by hand.
    pub standalone: Form,
    /// Declared with `contract(..., rest(...))`.
    pub combined: Form,
}

impl Pair {
    /// Both forms behind the middleware that both hosts apply. It rewrites an
    /// error that is not a problem already.
    pub fn behind_canonical_errors(mut self) -> Self {
        for form in [&mut self.standalone, &mut self.combined] {
            form.router = std::mem::take(&mut form.router).layer(axum::middleware::from_fn(
                toolkit::api::canonical_error_middleware,
            ));
        }
        self
    }

    /// Runs the call through both forms and requires the same outcome.
    pub async fn same(&self, what: &str, call: &Call, reply: &Reply) -> Outcome {
        let (standalone, combined) = tokio::join!(
            self.standalone.call(call, reply),
            self.combined.call(call, reply)
        );
        assert_eq!(standalone, combined, "{what}: {call:?}");
        combined
    }

    fn retryable(&self, operation: &Operation) -> bool {
        let base = self.combined.binding["base_path"].as_str().unwrap();
        let verb = &operation.call.method;
        self.combined.binding["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| {
                let path = m["path_template"].as_str().unwrap();
                format!("{base}{path}") == operation.path
                    && m["http_method"]
                        .as_str()
                        .unwrap()
                        .eq_ignore_ascii_case(verb)
            })
            .unwrap_or_else(|| panic!("{} is not in the binding", operation.name))["retryable"]
            .as_bool()
            .unwrap()
    }
}

fn faults() -> Vec<(&'static str, Reply)> {
    let plain = |status| Reply::json(status, &json!({ "error": status }));
    let with = |status, name, value| {
        let mut reply = plain(status);
        reply.headers.push((name, value));
        reply
    };
    let problem = Reply {
        headers: vec![("content-type", "application/problem+json")],
        ..Reply::json(
            409,
            &json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.aborted.v1~",
                "title": "Aborted",
                "status": 409,
                "detail": "a concurrent change won",
                "context": { "reason": "CONCURRENT_CHANGE" }
            }),
        )
    };
    let text = Reply {
        headers: vec![("content-type", "text/plain")],
        body: "not json".to_owned(),
        ..plain(200)
    };
    vec![
        ("400", plain(400)),
        ("401", plain(401)),
        ("403", plain(403)),
        ("404", plain(404)),
        ("409", plain(409)),
        ("429 with Retry-After", with(429, "retry-after", "1")),
        ("500", plain(500)),
        ("502", plain(502)),
        ("503 with Retry-After", with(503, "retry-after", "1")),
        ("504", plain(504)),
        ("a problem", problem),
        ("an undecodable success", text),
    ]
}

/// Requests that the routes must refuse before they dispatch.
fn malformed(call: &Call) -> Vec<(&'static str, Call)> {
    let mut calls = Vec::new();
    if call.content_type.is_some() {
        let with_body = |body: &str| Call {
            body: body.to_owned(),
            ..call.clone()
        };
        calls.push(("truncated JSON", with_body("{\"a\":")));
        calls.push(("a body of another type", with_body("true")));
        calls.push((
            "another content type",
            Call {
                content_type: Some("text/plain".to_owned()),
                ..call.clone()
            },
        ));
    }
    calls
}

/// Lists where two JSON values differ, one line per place.
fn differences(at: &str, standalone: &Value, combined: &Value, out: &mut Vec<String>) {
    match (standalone, combined) {
        (Value::Object(left), Value::Object(right)) => {
            let keys: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
            for key in keys {
                let side = |fields: &Map<String, Value>| fields.get(key).cloned();
                let (left, right) = (side(left), side(right));
                match (left, right) {
                    (Some(left), Some(right)) => {
                        differences(&format!("{at}/{key}"), &left, &right, out);
                    }
                    (left, right) => out.push(format!("{at}/{key}: {left:?} != {right:?}")),
                }
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                differences(&format!("{at}/{index}"), left, right, out);
            }
        }
        _ if standalone != combined => out.push(format!("{at}: {standalone} != {combined}")),
        _ => {}
    }
}

fn assert_same_json(what: &str, standalone: &Value, combined: &Value) {
    let mut found = Vec::new();
    differences("", standalone, combined, &mut found);
    assert!(found.is_empty(), "{what} differs:\n{}", found.join("\n"));
}

/// The contract of the projection must be the same in both forms: binding,
/// document, and, for each operation, what goes over HTTP.
pub async fn compare(pair: &Pair, overrides: &[(&'static str, Value)]) {
    assert_same_json("binding", &pair.standalone.binding, &pair.combined.binding);
    assert_same_json("OpenAPI", &pair.standalone.openapi, &pair.combined.openapi);

    let operations = operations(&pair.combined.openapi, overrides);
    let methods = pair.combined.binding["methods"].as_array().unwrap();
    assert_eq!(operations.len(), methods.len(), "every method has a route");
    for operation in &operations {
        let name = &operation.name;
        let success = Reply::json(200, &operation.response);
        let outcome = pair.same(name, &operation.call, &success).await;
        assert_eq!(outcome.answer.line, "200 OK", "{name}: {outcome:?}");
        assert_eq!(outcome.attempts.len(), 1, "{name}: attempts");
        let credentials = &outcome.attempts[0].headers;
        assert!(
            credentials.contains_key("authorization")
                != credentials.contains_key("x-toolkit-internal-token"),
            "{name}: exactly one plane authenticates, got {credentials:?}"
        );

        let attempts = if pair.retryable(operation) {
            ATTEMPTS as usize
        } else {
            1
        };
        for (fault, reply) in faults() {
            let what = format!("{name}, backend answers {fault}");
            let outcome = pair.same(&what, &operation.call, &reply).await;
            if reply.status == 503 {
                assert_eq!(outcome.attempts.len(), attempts, "{what}: attempts");
            }
        }

        for (fault, call) in malformed(&operation.call) {
            let what = format!("{name} with {fault}");
            let outcome = pair.same(&what, &call, &success).await;
            assert!(outcome.answer.line.starts_with('4'), "{what}: {outcome:?}");
            assert_eq!(outcome.attempts, [], "{what}: dispatched");
        }
    }
}

/// The backend answers later than the client waits: one operation that is
/// retried and one that is not, where the projection has them.
pub async fn compare_timeouts(pair: &Pair, overrides: &[(&'static str, Value)]) {
    let operations = operations(&pair.combined.openapi, overrides);
    for retryable in [true, false] {
        let Some(operation) = operations.iter().find(|o| pair.retryable(o) == retryable) else {
            continue;
        };
        let slow = Reply {
            delay: Duration::from_secs(30),
            ..Reply::json(200, &operation.response)
        };
        let what = format!("{}, backend is too slow", operation.name);
        let outcome = pair.same(&what, &operation.call, &slow).await;
        let attempts = if retryable { ATTEMPTS as usize } else { 1 };
        assert_eq!(outcome.attempts.len(), attempts, "{what}: attempts");
        assert!(outcome.answer.line.starts_with('5'), "{what}: {outcome:?}");
    }
}

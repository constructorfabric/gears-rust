//! The real route table, driven over HTTP.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use task_engine_sdk::gts::DEFAULT_QUEUE;
use toolkit::api::canonical_error_layer::canonical_error_middleware;
use toolkit::api::openapi_registry::OpenApiRegistryImpl;
use toolkit_security::SecurityContext;
use tower::ServiceExt;
use uuid::Uuid;

use super::register_routes;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, engine};

const BASE: &str = "/task-engine/v1";

struct Api {
    router: Router,
    ctx: SecurityContext,
}

impl Api {
    async fn new() -> Self {
        Self::with(crate::config::TaskEngineConfig::default()).await
    }

    async fn with(config: crate::config::TaskEngineConfig) -> Self {
        let state = crate::test_support::engine::engine_with(config)
            .await
            .into_state();
        let registry = OpenApiRegistryImpl::new();
        let router = register_routes(Router::new(), &registry, state)
            .layer(axum::middleware::from_fn(canonical_error_middleware));
        Self {
            router,
            // A subject of the operator tenant: it may hold queues too.
            ctx: ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT),
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{BASE}{path}"))
            .extension(self.ctx.clone());
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .expect("a request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("an answer");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("a body")
            .to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, body)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send("GET", path, None, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send("POST", path, None, Some(body)).await
    }
}

/// Whether a problem carries the reason code. The place of the code in
/// the body depends on the category of the error.
fn has_reason(problem: &Value, reason: &str) -> bool {
    problem.to_string().contains(&format!("\"{reason}\""))
}

#[tokio::test]
async fn a_task_lives_its_whole_life_over_http() {
    let api = Api::new().await;
    let new_task = json!({"type": EXPORT_TYPE, "input": {"report_id": "r-1"}});

    // A create needs its key.
    let (status, _) = api.post("/tasks", new_task.clone()).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
    let (status, task) = api
        .send("POST", "/tasks", Some("key-1"), Some(new_task.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{task}");
    let id = task["id"].as_str().expect("an id").to_owned();
    assert_eq!(task["state"], "queued");
    assert_eq!(task["type"], EXPORT_TYPE);
    // The same request again answers with the same task.
    let (status, again) = api
        .send("POST", "/tasks", Some("key-1"), Some(new_task))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["id"], task["id"]);

    let (status, claimed) = api
        .post(
            "/tasks/claim",
            json!({"queues": [DEFAULT_QUEUE], "worker_id": "worker-1"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let claim = &claimed["claims"][0];
    assert_eq!(claim["task"]["id"], task["id"]);
    let lease = json!({"lease_token": claim["lease"]["lease_token"]});
    let session = claimed["session_id"].clone();

    let (status, running) = api.post(&format!("/tasks/{id}/start"), lease.clone()).await;
    assert_eq!(
        (status, &running["state"]),
        (StatusCode::OK, &json!("running"))
    );
    let (status, beat) = api
        .post(
            "/tasks/heartbeat",
            json!({"session_id": session, "leases": [
                {"task_id": id, "lease_token": lease["lease_token"]}
            ]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{beat}");
    assert_eq!(beat["leases"][0]["status"], "active");
    let (status, _) = api
        .post(
            &format!("/tasks/{id}/progress"),
            json!({"lease_token": lease["lease_token"], "progress": {"percent": 40}}),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, done) = api
        .post(
            &format!("/tasks/{id}/complete"),
            json!({"lease_token": lease["lease_token"],
                "result": {"code": "success", "output": {"pages": 3}}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "completed");
    assert_eq!(done["result"]["output"]["pages"], 3);

    // The lease is over: a late call is told so.
    let (status, late) = api.post(&format!("/tasks/{id}/start"), lease).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(has_reason(&late, "LEASE_LOST"), "{late}");

    let (status, read) = api.get(&format!("/tasks/{id}")).await;
    assert_eq!(
        (status, &read["state"]),
        (StatusCode::OK, &json!("completed"))
    );
    let (status, page) = api.get("/tasks?view=tiny&limit=5").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().expect("items").len(), 1);
    let (status, count) = api.get("/tasks/count").await;
    assert_eq!((status, &count["count"]), (StatusCode::OK, &json!(1)));
    let (status, events) = api.get(&format!("/tasks/{id}/events")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(events["items"].as_array().expect("items").len() >= 4);
    let (status, notes) = api.get(&format!("/tasks/{id}/notes")).await;
    assert_eq!((status, &notes["version"]), (StatusCode::OK, &json!(0)));
    let (status, _) = api.get(&format!("/tasks/{}", Uuid::now_v7())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_queue_is_read_held_and_released_over_http() {
    let api = Api::new().await;
    let (status, queues) = api.get("/queues").await;
    assert_eq!(status, StatusCode::OK, "{queues}");
    assert!(
        queues["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|queue| queue["id"] == DEFAULT_QUEUE)
    );
    let path = format!("/admin/queues/{DEFAULT_QUEUE}/hold");
    let (status, held) = api.post(&path, json!({"reason": "maintenance"})).await;
    assert_eq!(status, StatusCode::OK, "{held}");
    assert_eq!(held["held"], true);
    assert_eq!(held["hold"]["reason"], "maintenance");
    let (status, read) = api.get(&format!("/queues/{DEFAULT_QUEUE}")).await;
    assert_eq!((status, &read["held"]), (StatusCode::OK, &json!(true)));
    let path = format!("/admin/queues/{DEFAULT_QUEUE}/release");
    let (status, released) = api.post(&path, json!({})).await;
    assert_eq!((status, &released["held"]), (StatusCode::OK, &json!(false)));
}

#[tokio::test]
async fn nothing_of_a_later_phase_is_accepted_and_ignored() {
    let api = Api::new().await;
    let id = Uuid::now_v7();
    // The routes of a later phase say so.
    for (method, path) in [
        ("PUT", format!("/tasks/{id}/child-limit")),
        ("POST", format!("/tasks/{id}/trash")),
        ("POST", format!("/tasks/{id}/restore")),
    ] {
        let (status, problem) = api.send(method, &path, None, Some(json!({}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {problem}");
        assert!(
            has_reason(&problem, "FEATURE_NOT_AVAILABLE"),
            "{path}: {problem}"
        );
    }
    // So do the fields of a later phase that the contract already has.
    for field in [
        json!({"max_active_children": 3}),
        json!({"parent_task_id": id, "parent_lease_token": Uuid::new_v4()}),
        json!({"predecessors": [{"task_id": id}]}),
    ] {
        let mut body = json!({"type": EXPORT_TYPE, "input": {"report_id": "r-1"}});
        for (name, value) in field.as_object().expect("an object") {
            body[name] = value.clone();
        }
        let (status, problem) = api.send("POST", "/tasks", Some("key-1"), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert!(
            has_reason(&problem, "FEATURE_NOT_AVAILABLE"),
            "{field}: {problem}"
        );
    }
    // A field the contract does not have is refused, not dropped.
    let body = json!({"type": EXPORT_TYPE, "input": {}, "tags": {"team": "a"}});
    let (status, _) = api.send("POST", "/tasks", Some("key-2"), Some(body)).await;
    assert!(status.is_client_error(), "{status}");
    let (status, _) = api.get("/tasks?sort=name").await;
    assert!(status.is_client_error(), "{status}");
    // And a wait of a later phase.
    let (status, problem) = api
        .post(
            &format!("/tasks/{id}/wait-conditions"),
            json!({"lease_token": Uuid::new_v4(), "conditions": [{"kind": "children"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert!(has_reason(&problem, "FEATURE_NOT_AVAILABLE"), "{problem}");
}

/// The contract of the gear. A route that is removed or renamed breaks
/// clients; this list changes only together with the SDK and the docs.
#[tokio::test]
async fn the_route_table_is_the_contract() {
    let state = engine().await.into_state();
    let registry = OpenApiRegistryImpl::new();
    let _router = register_routes(Router::new(), &registry, Arc::clone(&state));
    let mut actual: Vec<String> = registry
        .operation_specs
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    actual.sort();
    let mut expected: Vec<String> = [
        ("POST", "/tasks"),
        ("GET", "/tasks"),
        ("GET", "/tasks/count"),
        ("GET", "/tasks/{id}"),
        ("GET", "/tasks/{id}/lookup"),
        ("POST", "/tasks/{id}/cancel"),
        ("POST", "/tasks/{id}/pause"),
        ("POST", "/tasks/{id}/resume"),
        ("POST", "/tasks/{id}/retry"),
        ("PUT", "/tasks/{id}/name"),
        ("GET", "/tasks/{id}/notes"),
        ("PUT", "/tasks/{id}/notes"),
        ("GET", "/tasks/{id}/events"),
        ("GET", "/tasks/{id}/entries"),
        ("GET", "/tasks/{id}/entries/{entry_id}"),
        ("GET", "/tasks/{id}/wait-conditions"),
        ("PUT", "/tasks/{id}/child-limit"),
        ("POST", "/tasks/{id}/trash"),
        ("POST", "/tasks/{id}/restore"),
        ("POST", "/tasks/claim"),
        ("POST", "/tasks/register"),
        ("POST", "/tasks/heartbeat"),
        ("POST", "/tasks/{id}/start"),
        ("POST", "/tasks/{id}/progress"),
        ("POST", "/tasks/{id}/entries"),
        ("POST", "/tasks/{id}/complete"),
        ("POST", "/tasks/{id}/fail"),
        ("POST", "/tasks/{id}/release"),
        ("POST", "/tasks/{id}/wait-conditions"),
        ("GET", "/queues"),
        ("GET", "/queues/{id}"),
        ("POST", "/admin/queues/{id}/hold"),
        ("POST", "/admin/queues/{id}/release"),
    ]
    .iter()
    .map(|(method, path)| format!("{method}:{BASE}{path}"))
    .collect();
    expected.sort();
    assert_eq!(actual, expected);

    // Every operation has its own identifier and asks for a signed-in caller.
    let mut ids: Vec<String> = registry
        .operation_specs
        .iter()
        .map(|entry| entry.value().operation_id.clone().unwrap_or_default())
        .collect();
    ids.sort();
    let all = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), all, "operation identifiers repeat");
    assert!(ids.iter().all(|id| id.starts_with("task_engine.")));
}

#[tokio::test]
async fn the_admission_permits_count_only_the_routes_of_the_engine() {
    use crate::config::TaskEngineConfig;
    use crate::test_support::engine::engine_with;

    // No permit at all: every route under the permits answers 429.
    let mut config = TaskEngineConfig::default();
    config.admission.max_inflight_requests = 0;
    config.admission.execution_reserved_permits = 0;
    config.admission.acquire_timeout_ms = 1;
    let state = engine_with(config).await.into_state();
    let registry = OpenApiRegistryImpl::new();
    // The route of a gear that was registered before the engine.
    let before = Router::new().route(
        "/other-gear/v1/ping",
        axum::routing::get(|| async { "pong" }),
    );
    let router = register_routes(before, &registry, state)
        .layer(axum::middleware::from_fn(canonical_error_middleware));
    let get = |path: &str| {
        Request::builder()
            .method("GET")
            .uri(path)
            .extension(ctx_of(Uuid::new_v4(), Uuid::new_v4()))
            .body(Body::empty())
            .expect("a request")
    };

    let own = router
        .clone()
        .oneshot(get(&format!("{BASE}/queues")))
        .await
        .expect("an answer");
    assert_eq!(own.status(), StatusCode::TOO_MANY_REQUESTS);
    let other = router
        .oneshot(get("/other-gear/v1/ping"))
        .await
        .expect("an answer");
    assert_eq!(other.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_request_body_above_the_limit_is_refused_with_413() {
    // The smallest limit the configuration allows: one payload.
    let config = crate::config::TaskEngineConfig {
        max_request_body_bytes: 65_536,
        request_body_warn_bytes: 65_536,
        ..crate::config::TaskEngineConfig::default()
    };
    let api = Api::with(config).await;
    let filler = "x".repeat(70_000);

    // A create, a claim (which takes no permit) and a worker call: the
    // limit is the same on every route.
    for path in ["/tasks", "/tasks/claim", "/tasks/heartbeat"] {
        let (status, problem) = api
            .send("POST", path, Some("k1"), Some(json!({"filler": filler})))
            .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{path}: {problem}");
        assert!(
            has_reason(&problem, "PAYLOAD_TOO_LARGE"),
            "{path}: {problem}"
        );
    }

    // A body under the limit is read as before.
    let (status, body) = api
        .send(
            "POST",
            "/tasks",
            Some("k2"),
            Some(json!({"type": EXPORT_TYPE, "input": {"report_id": "r1"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_body_that_arrives_slowly_holds_no_admission_permit() {
    use crate::config::TaskEngineConfig;

    // One permit for the whole node, and none in reserve.
    let mut config = TaskEngineConfig::default();
    config.admission.max_inflight_requests = 1;
    config.admission.execution_reserved_permits = 0;
    config.admission.acquire_timeout_ms = 20;
    let api = Arc::new(Api::with(config).await);

    // Ten creates and ten heartbeats whose bodies never arrive.
    let stalled: Vec<_> = (0..20)
        .map(|n| {
            let api = Arc::clone(&api);
            tokio::spawn(async move {
                let path = if n % 2 == 0 {
                    "/tasks"
                } else {
                    "/tasks/heartbeat"
                };
                let never = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
                let request = Request::builder()
                    .method("POST")
                    .uri(format!("{BASE}{path}"))
                    .extension(api.ctx.clone())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from_stream(never))
                    .expect("a request");
                api.router.clone().oneshot(request).await
            })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // The permit is free: other callers are served, not answered 429.
    let (status, body) = api.get("/queues").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = api
        .send(
            "POST",
            "/tasks",
            Some("k1"),
            Some(json!({"type": EXPORT_TYPE, "input": {"report_id": "r1"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    for request in stalled {
        assert!(!request.is_finished());
        request.abort();
    }
}

#[tokio::test]
async fn work_that_already_runs_is_registered_over_http() {
    let mut config = crate::config::TaskEngineConfig::default();
    config.task_types = vec![crate::config::TaskTypeOverride {
        pattern: EXPORT_TYPE.to_owned(),
        registered: Some(true),
        worker_cancel: Some(crate::config::WorkerCancel::Allowed),
        ..crate::config::TaskTypeOverride::default()
    }];
    let api = Api::with(config).await;
    let body = json!({
        "task": {"type": EXPORT_TYPE, "input": {"report_id": "r-1"}},
        "worker_id": "runner-1",
        "lease_secs": 120
    });

    // A register needs its key, as a create does.
    let (status, _) = api.post("/tasks/register", body.clone()).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
    // Such a type is not created.
    let (status, _) = api
        .send("POST", "/tasks", Some("key-0"), Some(body["task"].clone()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, registered) = api
        .send("POST", "/tasks/register", Some("key-1"), Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(registered["task"]["state"], "running");
    assert_eq!(registered["task"]["assignment"]["worker_id"], "runner-1");
    let id = registered["task"]["id"].as_str().expect("an id").to_owned();
    let token = registered["lease"]["lease_token"].clone();
    let session = registered["session_id"].clone();
    assert!(token.is_string() && session.is_string(), "{registered}");

    // The same request again answers with the same task and lease.
    let (status, again) = api
        .send("POST", "/tasks/register", Some("key-1"), Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["task"]["id"], registered["task"]["id"]);
    assert_eq!(again["lease"]["lease_token"], token);
    assert_eq!(again["session_id"], session);

    // The worker keeps its lease and reports its own cancel.
    let (status, beat) = api
        .post(
            "/tasks/heartbeat",
            json!({"session_id": session, "leases": [{"task_id": id, "lease_token": token}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{beat}");
    let (status, ended) = api
        .post(
            &format!("/tasks/{id}/complete"),
            json!({
                "lease_token": token,
                "result": {
                    "code": "cancelled",
                    "warnings": [{"code": "CANCELLED_BY_WORKER", "message": "stopped"}]
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{ended}");
    assert_eq!(ended["state"], "cancelled");
    let (_, history) = api.get(&format!("/tasks/{id}/events")).await;
    assert!(
        history.to_string().contains("\"cancelled_by\":\"worker\""),
        "{history}"
    );
}

/// The parameters an operation declares in the `OpenAPI` document.
fn declared(
    registry: &OpenApiRegistryImpl,
    method: &str,
    path: &str,
) -> Vec<toolkit::api::operation_builder::ParamSpec> {
    registry
        .operation_specs
        .get(&format!("{method}:{BASE}{path}"))
        .unwrap_or_else(|| panic!("{method} {path} is a route"))
        .params
        .clone()
}

/// A client that is generated from the document sends only what the
/// document declares, with the type it declares. So what a handler needs
/// is declared as needed, and a number is declared as a number.
#[tokio::test]
async fn what_a_handler_needs_is_declared_in_the_document() {
    use toolkit::api::operation_builder::ParamLocation;

    let api = Api::new().await;
    let state = engine().await.into_state();
    let registry = OpenApiRegistryImpl::new();
    let _router = register_routes(Router::new(), &registry, state);

    // The key of a create is a required header of both routes that create.
    let task = json!({"type": EXPORT_TYPE, "input": {"report_id": "r-1"}});
    let registered = json!({"task": task, "worker_id": "runner-1", "lease_secs": 120});
    for (path, body) in [("/tasks", task.clone()), ("/tasks/register", registered)] {
        let params = declared(&registry, "POST", path);
        let key = params
            .iter()
            .find(|param| param.name == "Idempotency-Key")
            .unwrap_or_else(|| panic!("POST {path} declares no Idempotency-Key: {params:?}"));
        assert_eq!(key.location, ParamLocation::Header, "{path}");
        assert!(key.required, "{path}");
        assert_eq!(key.param_type, "string", "{path}");
        // And the handler refuses a call without it.
        let (status, _) = api.post(path, body).await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{path}");
    }
    // The document a client is generated from says the same.
    let document = serde_json::to_value(
        registry
            .build_openapi(&toolkit::api::openapi_registry::OpenApiInfo::default())
            .expect("the document"),
    )
    .expect("the document as JSON");
    let in_document = |path: &str, method: &str, name: &str| -> Value {
        document["paths"][format!("{BASE}{path}")][method]["parameters"]
            .as_array()
            .and_then(|all| all.iter().find(|param| param["name"] == name))
            .cloned()
            .unwrap_or_else(|| panic!("{method} {path} has no {name} in the document"))
    };
    for path in ["/tasks", "/tasks/register"] {
        let key = in_document(path, "post", "Idempotency-Key");
        assert_eq!(key["in"], "header", "{path}");
        assert_eq!(key["required"], true, "{path}");
    }
    let epoch = in_document("/tasks/{id}/lookup", "get", "lease_epoch");
    assert_eq!(epoch["required"], true);
    assert_eq!(epoch["schema"]["type"], "integer");
    let subject = in_document("/tasks/{id}/lookup", "get", "worker_subject");
    assert_eq!(subject["required"], true);
    assert_eq!(subject["schema"]["format"], "uuid");
    assert_eq!(
        in_document("/tasks", "get", "limit")["schema"]["type"],
        "integer"
    );

    // No other route takes the key.
    let with_key = registry
        .operation_specs
        .iter()
        .filter(|entry| {
            entry
                .value()
                .params
                .iter()
                .any(|param| param.location == ParamLocation::Header)
        })
        .count();
    assert_eq!(with_key, 2);

    // The lookup needs both of its parameters, a number and a UUID.
    let params = declared(&registry, "GET", "/tasks/{id}/lookup");
    let of = |name: &str| {
        params
            .iter()
            .find(|param| param.name == name)
            .unwrap_or_else(|| panic!("the lookup declares no {name}: {params:?}"))
    };
    let epoch = of("lease_epoch");
    assert_eq!(epoch.location, ParamLocation::Query);
    assert!(epoch.required);
    assert_eq!(epoch.param_type, "integer");
    assert_eq!(epoch.format.as_deref(), Some("int64"));
    let subject = of("worker_subject");
    assert_eq!(subject.location, ParamLocation::Query);
    assert!(subject.required);
    assert_eq!(subject.param_type, "string");
    assert_eq!(subject.format.as_deref(), Some("uuid"));
    // The handler agrees: with one of them missing, or of another type,
    // the call is refused.
    let id = Uuid::new_v4();
    let subject = Uuid::new_v4();
    for query in [
        String::new(),
        "?lease_epoch=1".to_owned(),
        format!("?worker_subject={subject}"),
        format!("?lease_epoch=one&worker_subject={subject}"),
        "?lease_epoch=1&worker_subject=somebody".to_owned(),
    ] {
        let (status, _) = api.get(&format!("/tasks/{id}/lookup{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
    // With both, the call gets as far as the task, which is not there.
    let (status, _) = api
        .get(&format!(
            "/tasks/{id}/lookup?lease_epoch=1&worker_subject={subject}"
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The size of a page is a number in every list, and is not needed.
    for path in ["/tasks", "/tasks/{id}/events", "/tasks/{id}/entries"] {
        let params = declared(&registry, "GET", path);
        let limit = params
            .iter()
            .find(|param| param.name == "limit")
            .unwrap_or_else(|| panic!("GET {path} declares no limit: {params:?}"));
        assert_eq!(limit.location, ParamLocation::Query, "{path}");
        assert!(!limit.required, "{path}");
        assert_eq!(limit.param_type, "integer", "{path}");
        // A name is declared once.
        assert_eq!(
            params.iter().filter(|param| param.name == "limit").count(),
            1,
            "{path}"
        );
    }
}

/// A path with its query, with the spaces as a client sends them.
fn spaced(path: &str) -> String {
    path.replace(' ', "%20")
}

/// Creates tasks one after the other; the ids, oldest first.
async fn tasks(api: &Api, count: usize) -> Vec<String> {
    let mut ids = Vec::new();
    for n in 0..count {
        let (status, task) = api
            .send(
                "POST",
                "/tasks",
                Some(&format!("key-{n}")),
                Some(json!({"type": EXPORT_TYPE, "input": {"report_id": format!("r-{n}")}})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{task}");
        ids.push(task["id"].as_str().expect("an id").to_owned());
    }
    ids
}

async fn cancel(api: &Api, id: &str) {
    let (status, task) = api.post(&format!("/tasks/{id}/cancel"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{task}");
    assert_eq!(task["state"], "cancelled", "{task}");
}

fn ids_of(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap_or_else(|| panic!("a page has items: {page}"))
        .iter()
        .map(|item| item["id"].as_str().expect("an id").to_owned())
        .collect()
}

fn keys_of(object: &Value) -> Vec<&str> {
    object
        .as_object()
        .unwrap_or_else(|| panic!("an object: {object}"))
        .keys()
        .map(String::as_str)
        .collect()
}

/// The page every list of the platform answers with, and nothing else.
fn next_of(page: &Value, limit: u64) -> Option<String> {
    assert_eq!(keys_of(page), ["items", "page_info"], "{page}");
    let info = &page["page_info"];
    assert_eq!(
        keys_of(info),
        ["limit", "next_cursor", "prev_cursor"],
        "{page}"
    );
    assert_eq!(info["limit"], limit, "{page}");
    // The lists of the engine page forward only.
    assert_eq!(info["prev_cursor"], Value::Null, "{page}");
    info["next_cursor"].as_str().map(str::to_owned)
}

#[tokio::test]
async fn a_search_takes_the_paging_and_the_order_of_the_platform() {
    let api = Api::new().await;
    let created = tasks(&api, 5).await;
    cancel(&api, &created[0]).await;
    cancel(&api, &created[1]).await;
    let newest_first: Vec<String> = created.iter().rev().cloned().collect();

    // Page by page, under both names of the two parameters.
    let (status, first) = api.get("/tasks?$top=2").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(ids_of(&first), newest_first[..2]);
    let cursor = next_of(&first, 2).expect("one more page");
    // The cursor is one the reader of the platform takes.
    let read = toolkit_odata::CursorV1::decode(&cursor).expect("a cursor of the platform");
    assert_eq!(read.s, "-created_at,-id");

    let (status, second) = api.get(&format!("/tasks?$skiptoken={cursor}&$top=2")).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(ids_of(&second), newest_first[2..4]);
    let cursor = next_of(&second, 2).expect("one more page");
    let (status, third) = api.get(&format!("/tasks?cursor={cursor}&limit=2")).await;
    assert_eq!(status, StatusCode::OK, "{third}");
    assert_eq!(ids_of(&third), newest_first[4..]);
    assert_eq!(next_of(&third, 2), None);

    // The default order by its name.
    let (status, named) = api
        .get(&spaced("/tasks?$orderby=created_at desc&$top=2"))
        .await;
    assert_eq!(status, StatusCode::OK, "{named}");
    assert_eq!(named, first);

    // By the time a task ended: ended tasks only, the last one first. The
    // page after takes its order from the cursor.
    let (status, ended) = api
        .get(&spaced("/tasks?$orderby=terminal_at desc&$top=1"))
        .await;
    assert_eq!(status, StatusCode::OK, "{ended}");
    assert_eq!(ids_of(&ended), [created[1].clone()]);
    let cursor = next_of(&ended, 1).expect("one more page");
    let read = toolkit_odata::CursorV1::decode(&cursor).expect("a cursor of the platform");
    assert_eq!(read.s, "-terminal_at,-id");
    let (status, rest) = api.get(&format!("/tasks?$skiptoken={cursor}&$top=1")).await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert_eq!(ids_of(&rest), [created[0].clone()]);
    assert_eq!(next_of(&rest, 1), None);

    // A cursor goes on under the filter it was made with.
    let filtered = spaced("$filter=state eq 'queued'");
    let (status, queued) = api.get(&format!("/tasks?{filtered}&$top=2")).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(ids_of(&queued), newest_first[..2]);
    let cursor = next_of(&queued, 2).expect("one more page");
    let (status, last) = api
        .get(&format!("/tasks?{filtered}&cursor={cursor}&$top=2"))
        .await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert_eq!(ids_of(&last), newest_first[2..3]);
    assert_eq!(next_of(&last, 2), None);
}

#[tokio::test]
async fn a_search_refuses_what_it_does_not_take_and_says_why() {
    let api = Api::new().await;
    let created = tasks(&api, 3).await;
    let (_, page) = api.get("/tasks?$top=1").await;
    let cursor = next_of(&page, 1).expect("one more page");
    let (_, page) = api
        .get(&spaced("/tasks?$filter=state eq 'queued'&$top=1"))
        .await;
    let of_queued = next_of(&page, 1).expect("one more page");
    // A cursor as the engine wrote it before it took the one of the
    // platform.
    let old = format!("c.{}", created[1].replace('-', ""));
    let forged = |signed: &str, direction: &str| {
        toolkit_odata::CursorV1 {
            k: vec![created[1].replace('-', "")],
            o: toolkit_odata::SortDir::Desc,
            s: signed.to_owned(),
            f: None,
            d: direction.to_owned(),
        }
        .encode()
        .expect("a cursor")
    };
    let of_another_list = forged("-priority,-id", "fwd");
    let backward = forged("-created_at,-id", "bwd");

    let not_built = Some("FEATURE_NOT_AVAILABLE");
    let no_option = Some("UNSUPPORTED_QUERY_PARAM");
    for (query, reason) in [
        // Not built yet.
        ("$orderby=created_at asc".to_owned(), not_built),
        ("$orderby=terminal_at asc".to_owned(), not_built),
        ("$orderby=created_at".to_owned(), not_built),
        ("$select=id".to_owned(), not_built),
        // Options the lists of the platform do not have.
        ("$skip=1".to_owned(), no_option),
        ("$count=true".to_owned(), no_option),
        ("$expand=events".to_owned(), no_option),
        // No order of a search.
        ("$orderby=priority desc".to_owned(), None),
        ("$orderby=created_at desc,priority desc".to_owned(), None),
        // The parameter before `$orderby`, and one that never was.
        ("order=finished_desc".to_owned(), None),
        ("sort=name".to_owned(), None),
        // No size of a page.
        ("limit=0".to_owned(), Some("INVALID_LIMIT")),
        ("$top=0".to_owned(), Some("INVALID_LIMIT")),
        ("limit=many".to_owned(), None),
        ("limit=2&$top=2".to_owned(), None),
        // No cursor.
        ("cursor=abc".to_owned(), Some("INVALID_CURSOR")),
        ("$skiptoken=abc".to_owned(), Some("INVALID_CURSOR")),
        (format!("cursor={old}"), Some("INVALID_CURSOR")),
        (format!("cursor={cursor}&$skiptoken={cursor}"), None),
        // A cursor keeps the order and the filter of its search.
        (
            format!("$orderby=created_at desc&cursor={cursor}"),
            Some("ORDER_WITH_CURSOR"),
        ),
        (
            format!("$filter=state eq 'running'&cursor={of_queued}"),
            Some("FILTER_MISMATCH"),
        ),
        (format!("cursor={of_queued}"), Some("FILTER_MISMATCH")),
        // A cursor of the platform that is none of a search.
        (format!("cursor={of_another_list}"), Some("INVALID_CURSOR")),
        (format!("cursor={backward}"), Some("INVALID_CURSOR")),
        // What the engine reads itself.
        ("view=huge".to_owned(), None),
        ("from=tomorrow".to_owned(), None),
        ("$filter=tags eq 'a'".to_owned(), None),
        ("$filter=state gt 'queued'".to_owned(), None),
        ("$filter=STATE eq 'queued'".to_owned(), None),
        // A selection with no field is no selection for the platform.
        ("$select=".to_owned(), Some("INVALID_SELECT")),
        // Given twice.
        ("view=tiny&view=full".to_owned(), None),
        (
            "from=2030-01-02T03:04:05Z&from=2031-01-02T03:04:05Z".to_owned(),
            None,
        ),
        ("$top=1&$top=2".to_owned(), None),
        // Nested deeper than the parser may be given, with a space after
        // `not` and without one.
        (format!("$filter={}priority eq 1", "not ".repeat(40)), None),
        (
            format!("$filter={}priority eq 1", "not".repeat(1_990)),
            None,
        ),
        (
            format!("$filter={}priority eq 1{}", "(".repeat(40), ")".repeat(40)),
            None,
        ),
    ] {
        let (status, problem) = api.get(&spaced(&format!("/tasks?{query}"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {problem}");
        match reason {
            Some(reason) => assert!(has_reason(&problem, reason), "{query}: {problem}"),
            None => assert!(
                !has_reason(&problem, "FEATURE_NOT_AVAILABLE"),
                "{query}: {problem}"
            ),
        }
    }
    // The same cursors with what they were made for.
    for query in [
        format!("cursor={cursor}"),
        format!("$filter=state eq 'queued'&cursor={of_queued}"),
        // A filter added to a search without one only narrows what follows.
        format!("$filter=state eq 'queued'&cursor={cursor}"),
    ] {
        let (status, page) = api.get(&spaced(&format!("/tasks?{query}"))).await;
        assert_eq!(status, StatusCode::OK, "{query}: {page}");
    }
}

#[tokio::test]
async fn a_count_takes_a_filter_and_a_time_range_and_nothing_of_a_page() {
    let api = Api::new().await;
    let created = tasks(&api, 3).await;
    cancel(&api, &created[0]).await;
    let (_, page) = api.get("/tasks?$top=1").await;
    let cursor = next_of(&page, 1).expect("one more page");

    let (status, all) = api.get("/tasks/count").await;
    assert_eq!(
        (status, &all["count"]),
        (StatusCode::OK, &json!(3)),
        "{all}"
    );
    let (status, ended) = api
        .get(&spaced("/tasks/count?$filter=state eq 'cancelled'"))
        .await;
    assert_eq!(
        (status, &ended["count"]),
        (StatusCode::OK, &json!(1)),
        "{ended}"
    );
    let (status, later) = api
        .get("/tasks/count?from=2999-01-01T00:00:00Z&to=2999-01-02T00:00:00Z")
        .await;
    assert_eq!(status, StatusCode::OK, "{later}");

    for query in [
        "$orderby=created_at desc".to_owned(),
        "$select=id".to_owned(),
        "$top=1".to_owned(),
        "limit=1".to_owned(),
        format!("$skiptoken={cursor}"),
        format!("cursor={cursor}"),
        "view=tiny".to_owned(),
        "$skip=1".to_owned(),
        "order=created_desc".to_owned(),
        // A name with no value is still a name.
        "$orderby=".to_owned(),
        "view=".to_owned(),
    ] {
        let (status, problem) = api.get(&spaced(&format!("/tasks/count?{query}"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {problem}");
    }
}

#[tokio::test]
async fn the_size_of_a_page_is_cut_to_the_limit_and_the_answer_says_it() {
    let api = Api::with(crate::config::TaskEngineConfig {
        search_max_top: 3,
        search_max_top_full: 2,
        ..crate::config::TaskEngineConfig::default()
    })
    .await;
    tasks(&api, 5).await;
    for (query, size) in [
        // Above the limit, and the default of 50 above the limit.
        ("limit=50", 3_u64),
        ("$top=50", 3),
        ("", 3),
        // A page of whole tasks has a limit of its own.
        ("view=full&limit=50", 2),
        ("view=full", 2),
        // Under the limit, as asked.
        ("limit=1", 1),
        ("view=full&$top=1", 1),
    ] {
        let (status, page) = api.get(&format!("/tasks?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {page}");
        assert!(next_of(&page, size).is_some(), "{query}");
        assert_eq!(
            page["items"].as_array().expect("items").len() as u64,
            size,
            "{query}"
        );
    }
}

#[tokio::test]
async fn the_history_and_the_entries_of_a_task_come_in_the_same_page() {
    let api = Api::new().await;
    let id = tasks(&api, 1).await.remove(0);
    let (status, claimed) = api
        .post(
            "/tasks/claim",
            json!({"queues": [DEFAULT_QUEUE], "worker_id": "worker-1"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let token = claimed["claims"][0]["lease"]["lease_token"].clone();
    for n in 0..5 {
        let (status, entry) = api
            .post(
                &format!("/tasks/{id}/entries"),
                json!({"lease_token": token, "type": task_engine_sdk::gts::ENTRY_NOTE,
                    "data": {"text": format!("step {n}")}}),
            )
            .await;
        assert!(status.is_success(), "{status}: {entry}");
    }
    // One more event than the create and the claim wrote.
    let (status, running) = api
        .post(&format!("/tasks/{id}/start"), json!({"lease_token": token}))
        .await;
    assert_eq!(status, StatusCode::OK, "{running}");

    for list in ["events", "entries"] {
        let path = format!("/tasks/{id}/{list}");
        let (status, all) = api.get(&path).await;
        assert_eq!(status, StatusCode::OK, "{list}: {all}");
        let everything = ids_of(&all);
        assert!(everything.len() >= 3, "{list}: {all}");
        let default_size = all["page_info"]["limit"].as_u64().expect("a size");
        assert!(default_size >= 3, "{list}: {all}");
        assert_eq!(next_of(&all, default_size), None, "{list}");

        // Two at a time, under both names of the two parameters.
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let query = match (&cursor, pages % 2) {
                (None, _) => "$top=2".to_owned(),
                (Some(cursor), 0) => format!("$skiptoken={cursor}&$top=2"),
                (Some(cursor), _) => format!("cursor={cursor}&limit=2"),
            };
            let (status, page) = api.get(&format!("{path}?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{list} {query}: {page}");
            pages += 1;
            let ids = ids_of(&page);
            assert!(!ids.is_empty() && ids.len() <= 2, "{list} {query}: {page}");
            seen.extend(ids);
            cursor = next_of(&page, 2);
            if cursor.is_none() {
                break;
            }
            assert!(pages < 20, "{list}: the pages do not end");
        }
        assert_eq!(seen, everything, "{list}");
        assert_eq!(pages, everything.len().div_ceil(2), "{list}");

        // These two lists have one order and no filter.
        for query in [
            "$orderby=id desc",
            "$filter=id eq 1",
            "$select=id",
            "order=desc",
            "cursor=not-a-cursor",
            "limit=many",
            "limit=1&$top=1",
            // No page of nothing, as in a search.
            "limit=0",
            "$top=0",
        ] {
            let (status, problem) = api.get(&spaced(&format!("{path}?{query}"))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{list} {query}: {problem}");
        }
        // With the reason code the search gives for it.
        let (_, problem) = api.get(&format!("{path}?limit=0")).await;
        assert!(has_reason(&problem, "INVALID_LIMIT"), "{list}: {problem}");
    }
}

/// The fields and comparisons the document offers for a filter, as a
/// generated client reads them.
fn offered(document: &Value, path: &str) -> std::collections::BTreeMap<String, Vec<String>> {
    serde_json::from_value(
        document["paths"][format!("{BASE}{path}")]["get"]["x-odata-filter"]["allowedFields"]
            .clone(),
    )
    .unwrap_or_else(|error| panic!("GET {path} offers no filter fields: {error}"))
}

#[tokio::test]
async fn the_document_offers_the_filter_the_search_reads() {
    use crate::domain::search::Filter;

    let state = engine().await.into_state();
    let registry = OpenApiRegistryImpl::new();
    let _router = register_routes(Router::new(), &registry, state);
    let document = serde_json::to_value(
        registry
            .build_openapi(&toolkit::api::openapi_registry::OpenApiInfo::default())
            .expect("the document"),
    )
    .expect("the document as JSON");

    let fields = offered(&document, "/tasks");
    assert_eq!(fields, offered(&document, "/tasks/count"));
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "assignee",
            "created_at",
            "priority",
            "queue",
            "state",
            "type",
            "urgency"
        ]
    );
    // A value each field takes.
    let value = |field: &str| match field {
        "state" => "'queued'",
        "urgency" => "'critical'",
        "priority" => "5",
        "created_at" => "2030-01-02T03:04:05Z",
        _ => "'a'",
    };
    let every = ["eq", "ne", "gt", "ge", "lt", "le", "in"];
    for (field, offered) in &fields {
        assert!(!offered.is_empty(), "{field}");
        for op in every {
            let text = if op == "in" {
                format!("{field} in ({}, {})", value(field), value(field))
            } else {
                format!("{field} {op} {}", value(field))
            };
            // What the document offers the search reads, and what it does
            // not offer the search refuses.
            assert_eq!(
                Filter::parse(Some(&text)).is_ok(),
                offered.iter().any(|name| name == op),
                "{text}"
            );
        }
        // Only a task that nobody holds has no value in a field.
        for op in ["eq", "ne"] {
            assert_eq!(
                Filter::parse(Some(&format!("{field} {op} null"))).is_ok(),
                field == "assignee",
                "{field} {op} null"
            );
        }
    }
    // A field with an order takes all comparisons, the others equality.
    assert_eq!(fields["priority"], every);
    assert_eq!(fields["created_at"], every);
    assert_eq!(fields["state"], ["eq", "ne", "in"]);

    // The sort orders are the two a search has, and no more.
    let params = |path: &str| -> Vec<Value> {
        document["paths"][format!("{BASE}{path}")]["get"]["parameters"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let named = |path: &str| -> Vec<String> {
        let mut names: Vec<String> = params(path)
            .iter()
            .filter(|param| param["in"] == "query")
            .map(|param| param["name"].as_str().expect("a name").to_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        named("/tasks"),
        [
            "$filter", "$orderby", "cursor", "from", "limit", "to", "view"
        ]
    );
    assert_eq!(named("/tasks/count"), ["$filter", "from", "to"]);
    assert_eq!(named("/tasks/{id}/events"), ["cursor", "limit"]);
    assert_eq!(named("/tasks/{id}/entries"), ["cursor", "limit"]);
    let order = params("/tasks")
        .into_iter()
        .find(|param| param["name"] == "$orderby")
        .expect("an order");
    assert_eq!(
        order["schema"]["enum"],
        json!(["created_at desc", "terminal_at desc"])
    );

    // And each of the three lists answers with the page of the platform.
    for (path, item) in [
        ("/tasks", "TaskEngineTaskDto"),
        ("/tasks/{id}/events", "TaskEngineEventDto"),
        ("/tasks/{id}/entries", "TaskEngineEntryDto"),
    ] {
        let answer = &document["paths"][format!("{BASE}{path}")]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        let name = answer["$ref"]
            .as_str()
            .unwrap_or_else(|| panic!("GET {path} names its answer: {answer}"))
            .rsplit('/')
            .next()
            .expect("a name")
            .to_owned();
        let page = &document["components"]["schemas"][&name];
        assert_eq!(
            keys_of(&page["properties"]),
            ["items", "page_info"],
            "{path}: {page}"
        );
        let of = page["properties"]["items"]["items"]["$ref"]
            .as_str()
            .unwrap_or_else(|| panic!("{path}: the items of {name} have a type: {page}"));
        assert!(of.ends_with(item), "{path}: {of}");
    }
}

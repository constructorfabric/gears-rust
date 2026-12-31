//! Where each method of [`TaskEngineApi`](crate::TaskEngineApi) is served
//! over REST.
//!
//! `#[toolkit::provides(transports = [local, rest])]` checks this description
//! against the contract when the engine starts, so a method without a route
//! stops the start. The REST client of this crate calls the same routes.
//!
//! A worker call names its task by the lease, so its `{task_id}` is bound to
//! the `lease` argument. Headers have no binding kind: the idempotency key
//! of a create is sent by the client and is not described here.

use toolkit_contract::ir::{
    HttpBindingIr, HttpFieldBinding, HttpMethod, HttpMethodBindingIr, StreamFraming,
};

/// The path of the REST API under the address of the engine.
pub const BASE_PATH: &str = "/task-engine/v1";

fn path(field: &str, param: &str) -> HttpFieldBinding {
    HttpFieldBinding::Path {
        field: field.to_owned(),
        param: param.to_owned(),
    }
}

fn method(
    name: &str,
    http_method: HttpMethod,
    route: &str,
    field_bindings: Vec<HttpFieldBinding>,
) -> HttpMethodBindingIr {
    HttpMethodBindingIr {
        method_name: name.to_owned(),
        // A read may always be sent again. A write is sent again only by the
        // client's own rule for the call, so it is not marked here.
        retryable: matches!(http_method, HttpMethod::Get),
        http_method,
        path_template: route.to_owned(),
        field_bindings,
        streaming: false,
        stream_framing: StreamFraming::default(),
        optional: false,
    }
}

fn get(name: &str, route: &str, bindings: Vec<HttpFieldBinding>) -> HttpMethodBindingIr {
    method(name, HttpMethod::Get, route, bindings)
}

fn post(name: &str, route: &str, mut bindings: Vec<HttpFieldBinding>) -> HttpMethodBindingIr {
    bindings.push(HttpFieldBinding::Body);
    method(name, HttpMethod::Post, route, bindings)
}

fn put(name: &str, route: &str, mut bindings: Vec<HttpFieldBinding>) -> HttpMethodBindingIr {
    bindings.push(HttpFieldBinding::Body);
    method(name, HttpMethod::Put, route, bindings)
}

/// The calls of a producer and of an operator on one task.
fn task_methods() -> Vec<HttpMethodBindingIr> {
    let task = || vec![path("task_id", "task_id")];
    vec![
        post("create_task", "/tasks", Vec::new()),
        get("get_task", "/tasks/{task_id}", task()),
        post("cancel_task", "/tasks/{task_id}/cancel", task()),
        post("pause_task", "/tasks/{task_id}/pause", task()),
        post("resume_task", "/tasks/{task_id}/resume", task()),
        post("retry_task", "/tasks/{task_id}/retry", task()),
        put("rename_task", "/tasks/{task_id}/name", task()),
        get("get_notes", "/tasks/{task_id}/notes", task()),
        put("update_notes", "/tasks/{task_id}/notes", task()),
        get("list_events", "/tasks/{task_id}/events", task()),
        get("list_entries", "/tasks/{task_id}/entries", task()),
        get(
            "get_entry",
            "/tasks/{task_id}/entries/{entry_id}",
            vec![path("task_id", "task_id"), path("entry_id", "entry_id")],
        ),
        get(
            "list_wait_conditions",
            "/tasks/{task_id}/wait-conditions",
            task(),
        ),
        get("search_tasks", "/tasks", Vec::new()),
        get("count_tasks", "/tasks/count", Vec::new()),
        get(
            "lookup_task",
            "/tasks/{task_id}/lookup",
            vec![path("request", "task_id")],
        ),
    ]
}

/// The calls on queues.
fn queue_methods() -> Vec<HttpMethodBindingIr> {
    let queue = || vec![path("queue", "queue")];
    vec![
        get("list_queues", "/queues", Vec::new()),
        get("get_queue", "/queues/{queue}", queue()),
        post("hold_queue", "/admin/queues/{queue}/hold", queue()),
        post("release_queue", "/admin/queues/{queue}/release", queue()),
    ]
}

/// The calls of a worker.
fn worker_methods() -> Vec<HttpMethodBindingIr> {
    let lease = || vec![path("lease", "task_id")];
    vec![
        post("register_task", "/tasks/register", Vec::new()),
        post("claim_tasks", "/tasks/claim", Vec::new()),
        post("start_task", "/tasks/{task_id}/start", lease()),
        post("heartbeat", "/tasks/heartbeat", Vec::new()),
        post("report_progress", "/tasks/{task_id}/progress", lease()),
        post("create_entry", "/tasks/{task_id}/entries", lease()),
        post("complete_task", "/tasks/{task_id}/complete", lease()),
        post("fail_task", "/tasks/{task_id}/fail", lease()),
        post("release_task", "/tasks/{task_id}/release", lease()),
        post("set_wait", "/tasks/{task_id}/wait-conditions", lease()),
    ]
}

/// [`TaskEngineApi`](crate::TaskEngineApi) on `/task-engine/v1`.
#[must_use]
pub fn task_engine_api_rest_http_binding() -> HttpBindingIr {
    let mut methods = task_methods();
    methods.extend(queue_methods());
    methods.extend(worker_methods());
    HttpBindingIr {
        base_path: BASE_PATH.to_owned(),
        methods,
    }
}

//! Routes of workers: claim tasks and report on the ones they hold.

use std::time::Duration;

use axum::Router;
use http::StatusCode;
use toolkit::api::OpenApiRegistry;

use super::{idempotency_key, route};
use crate::api::rest::{dto, handlers};

const TAG: &str = "Task Engine Workers";

/// A claim may wait for a task. Its deadline is the longest wait the
/// engine can be set to allow (`claim_max_wait_secs` is checked against
/// it) and a margin for the work of the claim itself.
const CLAIM_DEADLINE: Duration = task_engine_sdk::CLAIM_WAIT_MAX.saturating_add(CLAIM_MARGIN);
const CLAIM_MARGIN: Duration = Duration::from_secs(15);

pub(super) fn register(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = toolkit::api::operation_builder::OperationBuilder::post("/task-engine/v1/tasks/claim")
        .operation_id("task_engine.claim_tasks")
        .summary("Claim tasks from queues, waiting for one if asked")
        .tag(TAG)
        .authenticated()
        .exposed()
        .require_license_features::<super::License>([])
        .request_timeout(CLAIM_DEADLINE)
        .json_request::<dto::ClaimReq>(openapi, "The queues, the worker and how long to wait")
        .handler(handlers::claim_tasks)
        .json_response_with_schema::<dto::ClaimedDto>(
            openapi,
            StatusCode::OK,
            "The claimed tasks with their leases; none when nothing was ready",
        )
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
        .standard_errors(openapi)
        .register(router, openapi);
    route! {
        router, openapi, TAG;
        post "/tasks/register" as "register_task":
            "Register work that already runs: create, claim and start a task in one step";
        params { idempotency_key() }
        body dto::RegisterTaskReq:
            "The task, the worker and the lease. The `Idempotency-Key` header is required";
        handler handlers::register_task;
        .json_response_with_schema::<dto::RegisteredDto>(
            openapi,
            StatusCode::CREATED,
            "The new task, running, with its lease",
        )
        .json_response_with_schema::<dto::RegisteredDto>(
            openapi,
            StatusCode::OK,
            "The task an earlier request with the same key registered",
        )
        .problem_response(
            openapi,
            StatusCode::PRECONDITION_REQUIRED,
            "The `Idempotency-Key` header is missing",
        )
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/heartbeat" as "heartbeat": "Renew a worker session and its leases";
        body dto::HeartbeatReq: "The session and the leases the worker holds";
        handler handlers::heartbeat;
        .json_response_with_schema::<dto::HeartbeatDto>(
            openapi,
            StatusCode::OK,
            "The state of every lease of the request",
        )
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    router = report(router, openapi);
    finish(router, openapi)
}

fn report(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/start" as "start_task": "Start a claimed task";
        path { "id": "The task" }
        body dto::LeaseReq: "The lease of the task";
        handler handlers::start_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The running task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/progress" as "report_progress": "Report the progress of a task";
        path { "id": "The task" }
        body dto::ProgressReq: "The lease and how far the task is";
        handler handlers::report_progress;
        .no_content_response(StatusCode::NO_CONTENT, "The report was taken")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/entries" as "create_entry": "Attach an entry to a task";
        path { "id": "The task" }
        body dto::EntryReq: "The lease and the entry";
        handler handlers::create_entry;
        .json_response_with_schema::<dto::EntryDto>(openapi, StatusCode::CREATED, "The entry")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    router
}

fn finish(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/complete" as "complete_task": "Complete a task with its result";
        path { "id": "The task" }
        body dto::CompleteReq: "The lease and the result";
        handler handlers::complete_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The finished task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/fail" as "fail_task":
            "Fail an attempt; the engine tries again when the retry rule allows it";
        path { "id": "The task" }
        body dto::FailReq: "The lease and the error";
        handler handlers::fail_task;
        .json_response_with_schema::<dto::TaskDto>(
            openapi,
            StatusCode::OK,
            "The task: waiting for its next attempt, or failed",
        )
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/release" as "release_task": "Give a task back without failing it";
        path { "id": "The task" }
        body dto::ReleaseReq: "The lease, an optional delay and a reason";
        handler handlers::release_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task, queued again")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/wait-conditions" as "set_wait":
            "Park a task until its wait conditions are met";
        path { "id": "The task" }
        body dto::SetWaitReq: "The lease and the group of conditions";
        handler handlers::set_wait;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The waiting task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    router
}

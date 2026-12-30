//! Routes of API consumers: create, read, search and steer tasks.

use axum::Router;
use http::StatusCode;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{OperationBuilderODataExt, ParamSpec};

use super::{idempotency_key, page_size, route};
use crate::api::rest::{dto, handlers};
use crate::domain::search::{Field, ORDER_BY_CREATION, ORDER_BY_FINISH};

/// What the three lists say about their cursor.
const CURSOR: &str = "The `page_info.next_cursor` of the page before. `$skiptoken` is the same";

/// The `$orderby` of a search: the two orders an index serves.
fn order_by() -> ParamSpec {
    ParamSpec::query("$orderby")
        .enum_values([
            format!("{ORDER_BY_CREATION} desc"),
            format!("{ORDER_BY_FINISH} desc"),
        ])
        .description(
            "The sort order: newest created first (default), or newest ended first, for a \
             filter that takes ended tasks only. An ascending order is not available yet. \
             Not together with a cursor, which keeps the order of its search",
        )
}

const TAG: &str = "Task Engine Tasks";

pub(super) fn register(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = read(router, openapi);
    router = steer(router, openapi);
    router = follow(router, openapi);
    later_phase(router, openapi)
}

fn read(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        post "/tasks" as "create_task": "Create a task";
        params { idempotency_key() }
        body dto::CreateTaskReq: "The task. The `Idempotency-Key` header is required";
        handler handlers::create_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::CREATED, "The new task")
        .json_response_with_schema::<dto::TaskDto>(
            openapi,
            StatusCode::OK,
            "The task an earlier request with the same key created",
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
        get "/tasks" as "search_tasks": "Search tasks";
        query {
            "from": "Only tasks at or after this time (RFC 3339)",
            "to": "Only tasks before this time (RFC 3339)",
            "view": "`tiny`, `short` (default), `long` or `full`",
            "cursor": CURSOR,
        }
        params { page_size(), order_by() }
        handler handlers::search_tasks;
        .json_response_with_schema::<toolkit_odata::Page<dto::TaskDto>>(
            openapi,
            StatusCode::OK,
            "A page of tasks",
        )
        .with_odata_filter::<Field>()
    }
    route! {
        router, openapi, TAG;
        get "/tasks/count" as "count_tasks": "Count the tasks a search would return";
        query {
            "from": "Only tasks at or after this time (RFC 3339)",
            "to": "Only tasks before this time (RFC 3339)",
        }
        handler handlers::count_tasks;
        .json_response_with_schema::<dto::TaskCountDto>(openapi, StatusCode::OK, "The capped count")
        .with_odata_filter::<Field>()
    }
    route! {
        router, openapi, TAG;
        get "/tasks/{id}" as "get_task": "Get a task";
        path { "id": "The task" }
        handler handlers::get_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
    }
    route! {
        router, openapi, TAG;
        get "/tasks/{id}/lookup" as "lookup_task": "Check a task for a resource gear";
        path { "id": "The task" }
        params {
            ParamSpec::query("lease_epoch")
                .required(true)
                .param_type("integer")
                .format("int64")
                .description("The lease epoch the worker presented"),
            ParamSpec::query("worker_subject")
                .required(true)
                .format("uuid")
                .description("The subject of the worker"),
        }
        handler handlers::lookup_task;
        .json_response_with_schema::<dto::LookupDto>(
            openapi,
            StatusCode::OK,
            "Who the task belongs to and what its creator may do",
        )
    }
    router
}

fn steer(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/cancel" as "cancel_task": "Cancel a task";
        path { "id": "The task" }
        body dto::CancelReq: "How to cancel, and why";
        handler handlers::cancel_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/pause" as "pause_task": "Pause a task";
        path { "id": "The task" }
        body dto::ReasonReq: "Why";
        handler handlers::pause_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/resume" as "resume_task": "Resume a paused task";
        path { "id": "The task" }
        body dto::ReasonReq: "Why";
        handler handlers::resume_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/retry" as "retry_task": "Run a failed task again";
        path { "id": "The task" }
        handler handlers::retry_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task, queued again")
    }
    route! {
        router, openapi, TAG;
        put "/tasks/{id}/name" as "rename_task": "Rename a task";
        path { "id": "The task" }
        body dto::RenameReq: "The new name; empty clears it";
        handler handlers::rename_task;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        get "/tasks/{id}/notes" as "get_notes": "Read the notes of a task";
        path { "id": "The task" }
        handler handlers::get_notes;
        .json_response_with_schema::<dto::NotesDto>(
            openapi,
            StatusCode::OK,
            "The notes; version 0 and no text when the task has none",
        )
    }
    route! {
        router, openapi, TAG;
        put "/tasks/{id}/notes" as "update_notes": "Replace the notes of a task";
        path { "id": "The task" }
        body dto::NotesReq: "The new text and the version the caller read";
        handler handlers::update_notes;
        .json_response_with_schema::<dto::NotesDto>(openapi, StatusCode::OK, "The notes")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    router
}

fn follow(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        get "/tasks/{id}/events" as "list_events": "Read the history of a task";
        path { "id": "The task" }
        query {
            "cursor": CURSOR,
        }
        params { page_size() }
        handler handlers::list_events;
        .json_response_with_schema::<toolkit_odata::Page<dto::EventDto>>(
            openapi,
            StatusCode::OK,
            "A page of events",
        )
    }
    route! {
        router, openapi, TAG;
        get "/tasks/{id}/entries" as "list_entries": "List the entries of a task";
        path { "id": "The task" }
        query {
            "cursor": CURSOR,
        }
        params { page_size() }
        handler handlers::list_entries;
        .json_response_with_schema::<toolkit_odata::Page<dto::EntryDto>>(
            openapi,
            StatusCode::OK,
            "A page of entries",
        )
    }
    route! {
        router, openapi, TAG;
        get "/tasks/{id}/entries/{entry_id}" as "get_entry": "Get an entry of a task";
        path { "id": "The task", "entry_id": "The entry" }
        handler handlers::get_entry;
        .json_response_with_schema::<dto::EntryDto>(openapi, StatusCode::OK, "The entry")
    }
    route! {
        router, openapi, TAG;
        get "/tasks/{id}/wait-conditions" as "list_wait_conditions":
            "List what a task waits for";
        path { "id": "The task" }
        handler handlers::list_wait_conditions;
        .json_array_response_with_schema::<dto::WaitConditionDto>(
            openapi,
            StatusCode::OK,
            "The conditions of the task",
        )
    }
    router
}

/// Routes of a later phase: they answer `400` `FEATURE_NOT_AVAILABLE`.
fn later_phase(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        put "/tasks/{id}/child-limit" as "set_child_limit":
            "Change the child limit of a task (not available in this phase)";
        path { "id": "The task" }
        handler handlers::later_phase;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/trash" as "trash_task":
            "Move a task to the recycle bin (not available in this phase)";
        path { "id": "The task" }
        handler handlers::later_phase;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
    }
    route! {
        router, openapi, TAG;
        post "/tasks/{id}/restore" as "restore_task":
            "Restore a task from the recycle bin (not available in this phase)";
        path { "id": "The task" }
        handler handlers::later_phase;
        .json_response_with_schema::<dto::TaskDto>(openapi, StatusCode::OK, "The task")
    }
    router
}

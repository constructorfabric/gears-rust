//! Routes of queues: read them, hold and release their dispatch.

use axum::Router;
use http::StatusCode;
use toolkit::api::OpenApiRegistry;

use super::route;
use crate::api::rest::{dto, handlers};

const TAG: &str = "Task Engine Queues";

pub(super) fn register(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    route! {
        router, openapi, TAG;
        get "/queues" as "list_queues": "List the queues with the caller's tasks in them";
        handler handlers::list_queues;
        .json_response_with_schema::<dto::QueueListDto>(openapi, StatusCode::OK, "The queues")
    }
    route! {
        router, openapi, TAG;
        get "/queues/{id}" as "get_queue": "Get a queue";
        path { "id": "The GTS identifier of the queue" }
        handler handlers::get_queue;
        .json_response_with_schema::<dto::QueueDto>(openapi, StatusCode::OK, "The queue")
    }
    route! {
        router, openapi, TAG;
        post "/admin/queues/{id}/hold" as "hold_queue":
            "Hold a queue: it takes tasks but gives none to workers";
        path { "id": "The GTS identifier of the queue" }
        body dto::ReasonReq: "Why";
        handler handlers::hold_queue;
        .json_response_with_schema::<dto::QueueDto>(openapi, StatusCode::OK, "The held queue")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    route! {
        router, openapi, TAG;
        post "/admin/queues/{id}/release" as "release_queue": "Release a held queue";
        path { "id": "The GTS identifier of the queue" }
        body dto::ReasonReq: "Why";
        handler handlers::release_queue;
        .json_response_with_schema::<dto::QueueDto>(openapi, StatusCode::OK, "The queue")
        .error_413(openapi)
        .error_415(openapi)
        .error_422(openapi)
    }
    router
}

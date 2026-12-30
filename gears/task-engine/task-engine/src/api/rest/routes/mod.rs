//! The route table of `/task-engine/v1`, with its `OpenAPI` description.
//!
//! One line of the table is one call of the service layer. The table holds
//! the routes of p1 and the three task routes of a later phase that answer
//! `400` `FEATURE_NOT_AVAILABLE`, so that a client written against the
//! full contract gets a clear answer.

use std::sync::Arc;

use axum::Router;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{
    CORE_GLOBAL_BASE_LICENSE_FEATURE, LicenseFeature, ParamSpec,
};

use crate::api::rest::admission::{Admission, admit};
use crate::gear::State;

mod queues;
mod tasks;
mod workers;

/// The license feature of the routes: the base platform.
pub(super) struct License;

impl AsRef<str> for License {
    fn as_ref(&self) -> &'static str {
        CORE_GLOBAL_BASE_LICENSE_FEATURE
    }
}

impl LicenseFeature for License {}

/// The `Idempotency-Key` header of a call that creates a task.
///
/// The header is required, and the document must say so as a parameter:
/// a client generated from the document sends only what is declared, and
/// a call without the header is answered `428`.
pub(super) fn idempotency_key() -> ParamSpec {
    ParamSpec::header("Idempotency-Key")
        .required(true)
        .description(
            "A key of the caller for this create. A second request with the same key and the \
             same body gets the task of the first; with another body it is refused",
        )
}

/// The `limit` of a list: a number, not a string.
pub(super) fn page_size() -> ParamSpec {
    ParamSpec::query("limit")
        .param_type("integer")
        .format("int32")
        .minimum(1.0)
        .description("The size of a page; `$top` is the same")
}

/// Describes one route and adds it to the router.
///
/// Every route is exposed: when the engine runs in a process of its own,
/// the edge forwards the exposed routes only, and a caller must get the
/// same API there as from an engine inside the server.
///
/// `path` and `query` list the parameters for the `OpenAPI` document; a
/// parameter of `query` is an optional string. `params` takes whole
/// [`ParamSpec`]s, for a header and for a query parameter that is required
/// or is no string. The tokens after `handler` are the responses of the
/// route, written as the builder calls they are.
macro_rules! route {
    (
        $router:ident, $openapi:ident, $tag:expr;
        $method:ident $path:literal as $operation:literal: $summary:literal;
        $(path { $($path_param:literal: $path_text:literal),* $(,)? })?
        $(query { $($query_param:literal: $query_text:expr),* $(,)? })?
        $(params { $($param:expr),* $(,)? })?
        $(body $request:ty: $request_text:literal;)?
        handler $handler:expr;
        $($responses:tt)*
    ) => {
        $router = toolkit::api::operation_builder::OperationBuilder::$method(
                concat!("/task-engine/v1", $path),
            )
            .operation_id(concat!("task_engine.", $operation))
            .summary($summary)
            .tag($tag)
            .authenticated()
            .exposed()
            .require_license_features::<$crate::api::rest::routes::License>([])
            $($(.path_param($path_param, $path_text))*)?
            $($(.query_param($query_param, false, $query_text))*)?
            $($(.param($param))*)?
            $(.json_request::<$request>($openapi, $request_text))?
            .handler($handler)
            $($responses)*
            .standard_errors($openapi)
            .register($router, $openapi);
    };
}
pub(super) use route;

/// Adds every route of the gear to the router.
pub(crate) fn register_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    state: Arc<State>,
) -> Router {
    // The router that comes in holds the routes of the gears registered
    // before this one, and a layer wraps every route of the router it is
    // put on. So the routes of the engine are built on a router of their
    // own: its admission permits must not count, or refuse, the requests
    // of other gears.
    let mut own = Router::new();
    own = tasks::register(own, openapi);
    own = workers::register(own, openapi);
    own = queues::register(own, openapi);
    // The limit of a request body (DESIGN §2.2), for every route of the
    // engine: the admission layer reads no more than this, and the body
    // extractors of the handlers get the same limit in place of the
    // default of the host.
    let size = |bytes: u32| usize::try_from(bytes).unwrap_or(usize::MAX);
    let body_limit = size(state.config.max_request_body_bytes);
    let body_warn = size(state.config.request_body_warn_bytes);
    let admission = Arc::new(
        Admission::sharing(&state.config.admission, Arc::clone(&state.gate))
            .with_body_sizes(body_limit, body_warn),
    );
    let own = own
        .layer(axum::middleware::from_fn(move |request, next| {
            admit(Arc::clone(&admission), request, next)
        }))
        .layer(axum::extract::DefaultBodyLimit::max(body_limit))
        .layer(axum::Extension(state));
    router.merge(own)
}

#[cfg(test)]
#[path = "../routes_tests.rs"]
mod routes_tests;

#[cfg(test)]
#[path = "../client_tests.rs"]
mod client_tests;
#[cfg(test)]
#[path = "../remote_worker_tests.rs"]
mod remote_worker_tests;

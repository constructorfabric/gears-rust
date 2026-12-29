//! Keeps requests from an instance whose storage backends have not all
//! started: another instance may be able to serve them.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use toolkit::api::canonical_prelude::CanonicalError;

use crate::domain::error::DomainError;
use crate::infra::backend::Startup;

/// `routes`, each answering `503` until every storage backend of `startup` has
/// started.
///
/// Give it the gear's own ingest and delivery routes, never the host's router,
/// which in one process carries the routes of other gears. A path none of
/// `routes` matches stays the host's `404`. The in-process `LocalBroker` has no
/// such gate: its caller has no other instance to go to. A publish to a topic
/// already provisioned is stored now and delivered once the backend has
/// started; one to any other topic fails with the retryable `503` error until
/// the topic is provisioned. The SDK leaves and joins again after a JOIN whose
/// SEEK fails.
pub fn gated(routes: Router, startup: Arc<Startup>) -> Router {
    routes.route_layer(from_fn_with_state(startup, refuse_until_started))
}

async fn refuse_until_started(
    State(startup): State<Arc<Startup>>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(name) = startup.pending() {
        return CanonicalError::from(DomainError::StorageUnavailable {
            reason: format!("registry entry '{name}' has not started"),
            source: None,
        })
        .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
#[path = "startup_gate_tests.rs"]
mod startup_gate_tests;

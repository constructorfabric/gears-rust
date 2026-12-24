//! The gateway's HTTP middleware.
//!
//! The layers themselves live in `toolkit-http-middleware`, shared with the
//! `OoP` listeners; the modules here keep their `api_gateway::middleware::*`
//! paths. What stays gateway-local is what couples to the gateway: the route
//! policy over the reverse-proxy table and `require_auth_by_default` with CORS
//! preflight handling (`auth`), the `ClientIp` handler extension (`client_ip`),
//! per-route body and timeout limits, and the projections of `OperationSpec`s
//! and gateway config into the shared layers' neutral inputs.
pub use toolkit_http_middleware::{access_log, common, errors, http_metrics, request_id};

pub mod auth;
pub mod client_ip;
pub mod license_validation;
pub mod mime_validation;
pub(crate) mod request_body_limit;
pub mod request_timeout;
pub mod scope_enforcement;
pub mod throttling;

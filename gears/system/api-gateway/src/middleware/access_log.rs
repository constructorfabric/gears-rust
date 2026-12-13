//! Structured HTTP access log, re-exported from
//! [`toolkit_http_middleware::access_log`] so the `OoP` server and the gateway
//! share one implementation. Kept at this path for existing callers.

pub use toolkit_http_middleware::access_log::access_log_middleware;

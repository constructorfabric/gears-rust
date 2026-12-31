pub mod api;
pub mod body;
pub mod codec;
pub mod error;
pub mod field;
pub mod gts;
pub mod multipart;
pub mod plugin;
pub mod precondition;
pub mod quota;
pub mod reason;
pub mod sse;
pub mod ws;

pub mod models;

// The GTS declarations of this crate, published by the OAGW gear.
toolkit_gts::declare_gts_inventory!();

/// Request header that names the CredStore secret OAGW injects for this
/// request (ADR-0022), for example `cred://tenant-a-openai`. Accepted only by
/// upstreams whose effective API-key auth is in `request_ref` mode; OAGW
/// strips it before forwarding. Set it on the `http::Request` passed to
/// [`ServiceGatewayClientV1::proxy_request`] or on a REST proxy call.
pub const SECRET_REF_HEADER: &str = "x-oagw-secret-ref";

/// Response header set to `true` on a REST proxy response whose body the
/// gateway cut at a limit. The SDK path carries [`api::BodyTruncated`] in the
/// response extensions instead.
pub const BODY_TRUNCATED_HEADER: &str = "x-oagw-body-truncated";

pub use models::{
    AuthConfig, BudgetConfig, BudgetMode, BurstConfig, CircuitBreakerConfig, CorsConfig,
    CorsHttpMethod, CreateRouteRequest, CreateRouteRequestBuilder, CreateUpstreamRequest,
    CreateUpstreamRequestBuilder, Endpoint, GrpcMatch, HeadersConfig, HttpMatch, HttpMethod,
    ListQuery, MatchRules, PassthroughMode, PathSuffixMode, PluginBinding, PluginsConfig,
    RateLimitAlgorithm, RateLimitConfig, RateLimitScope, RateLimitStrategy, RequestHeaderRules,
    ResponseHeaderRules, Revision, Route, Scheme, Server, SharingMode, SustainedRate,
    UpdateRouteRequest, UpdateRouteRequestBuilder, UpdateUpstreamRequest,
    UpdateUpstreamRequestBuilder, Upstream, Window,
};

pub use api::ServiceGatewayClientV1;
pub use api::{BodyTruncated, ErrorSource};
pub use body::Body;
pub use codec::Json;
pub use error::{
    ServiceGatewayError, StreamClosedByGateway, StreamIdleTimeout, StreamingError,
    WebSocketLimitKind,
};
pub use gts::{
    APIKEY_AUTH_PLUGIN_ID, AUTH_PLUGIN_SCHEMA, AWS_SIGV4_AUTH_PLUGIN_ID, GUARD_PLUGIN_SCHEMA,
    HTTP_PROTOCOL_ID, PROTOCOL_SCHEMA, PROXY_SCHEMA, ROUTE_SCHEMA, TRANSFORM_PLUGIN_SCHEMA,
    UPSTREAM_SCHEMA,
};
pub use multipart::{MultipartBody, MultipartError, Part};
pub use sse::{FromServerEvent, ServerEvent, ServerEventsResponse, ServerEventsStream};
#[cfg(feature = "axum")]
pub use ws::axum_adapter;
pub use ws::{
    FromWebSocketMessage, WebSocketCloseFrame, WebSocketConfig, WebSocketHandshake,
    WebSocketMessage, WebSocketReceiver, WebSocketSender, WebSocketSink, WebSocketStream,
    WebSocketStreamReceiver, WebSocketTunnel, WebSocketUpgradeError,
};

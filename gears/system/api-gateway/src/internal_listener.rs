//! Flight Control's internal listener (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`, "Flight Control internal
//! listener").
//!
//! The edge listener (`bind_addr`) serves external clients; the optional
//! internal listener (`internal_bind_addr`) serves the routes other processes
//! call, over TLS from `internal_tls` when set. Both serve one router, built
//! once with one middleware stack, so the auth layers of a route are the same
//! on either listener. Which routes a listener serves is decided per request
//! by [`route_surface_gate`]:
//!
//! - A route is *internal* when its operation is not exposed
//!   ([`OperationSpec::is_internal`]): every platform-plane route, and every
//!   route not marked `.exposed()`, such as the types-registry routes and
//!   the REST projection of authz-resolver.
//! - The internal listener serves internal routes only: no `/docs`,
//!   `/openapi.json`, health probe, exposed route or reverse-proxy fallback.
//! - The edge listener serves everything, as before, unless
//!   `internal_routes_on_edge: false` (set by the secure installation
//!   profile); it then answers 404 for internal routes.
//! - A listener that refuses routes (the internal listener; the edge with
//!   `internal_routes_on_edge: false`) answers a refused route and a path
//!   that matches no route with the same response, from the gate: 404, or
//!   during start-up the retryable `503` starting response the edge gives for
//!   a route that is not attached yet. The router gets its own fallback so a
//!   path under `prefix_path` reaches the gate too. On the edge with the
//!   reverse proxy, unmatched requests still go to the proxy.
//!
//! The listener a request arrived on travels as the [`ListenerSurface`]
//! request extension, inserted by the internal listener's service; a request
//! without it came in on the edge. On the internal listener the client
//! address is the peer address: `trusted_proxy_hops` is the edge's.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context as _;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use axum::{Extension, Router};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use toolkit::api::OperationSpec;
use toolkit::bootstrap::tls::{
    API_GATEWAY_INTERNAL_LISTENER, ListenerTlsCheck, build_listener_tls,
    check_internal_listener_configured, check_listener_tls,
};
use toolkit::runtime::{TlsListener, TlsListenerOptions, TlsMakeService};
use toolkit_contract::runtime::tls::ClientTlsContext;
use toolkit_http_middleware::client_ip::DirectPeer;
use toolkit_security::tls::{BetweenProcesses, ServerTls};

use crate::config::ApiGatewayConfig;

/// The `listener` label of the internal listener's TLS handshake audit
/// events and metric.
pub const INTERNAL_LISTENER_NAME: &str = "api_gateway_internal";

/// The listener a request arrived on (request extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerSurface {
    /// The internal listener (`internal_bind_addr`).
    Internal,
}

/// Whether `request` arrived on the internal listener.
pub fn arrived_internal<B>(request: &axum::http::Request<B>) -> bool {
    request.extensions().get::<ListenerSurface>() == Some(&ListenerSurface::Internal)
}

/// The router a [`RouteSurfaces`] gate is layered on.
#[derive(Debug, Clone, Copy)]
pub struct GatedRouter {
    /// Whether the edge keeps serving internal routes
    /// (`internal_routes_on_edge`).
    pub edge_serves_internal: bool,
    /// The reverse-proxy fallback answers unmatched requests on the edge.
    pub proxy_fallback: bool,
    /// The response to a refused route: the one the router gives a path that
    /// matches no route. [`not_found`] in the final router; in a start-up
    /// router the retryable `503` starting response, so a worker retries
    /// instead of taking a `404` for a route that is not attached yet.
    pub refusal: fn() -> Response,
}

/// A bare 404, which the canonical error layer turns into a problem.
pub fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// Which listener serves which route; the state of [`route_surface_gate`].
#[derive(Debug, Clone)]
pub struct RouteSurfaces {
    /// Route template (unprefixed, as declared) → method → internal.
    routes: Arc<HashMap<String, HashMap<Method, bool>>>,
    router: GatedRouter,
}

impl RouteSurfaces {
    /// Classify the operations of `specs`.
    pub fn from_specs<'a>(
        specs: impl IntoIterator<Item = &'a OperationSpec>,
        gated: GatedRouter,
    ) -> Self {
        let mut routes: HashMap<String, HashMap<Method, bool>> = HashMap::new();
        for spec in specs {
            routes
                .entry(spec.path.clone())
                .or_default()
                .insert(spec.method.clone(), spec.is_internal());
        }
        Self {
            routes: Arc::new(routes),
            router: gated,
        }
    }

    /// Whether `method` on `template` is internal; `None` when no operation
    /// declares it. An undeclared `HEAD` is the declared `GET`, as axum
    /// answers it.
    fn internal(&self, method: &Method, template: &str) -> Option<bool> {
        let methods = self.routes.get(template)?;
        methods.get(method).copied().or_else(|| {
            (*method == Method::HEAD)
                .then(|| methods.get(&Method::GET).copied())
                .flatten()
        })
    }

    /// Whether the internal listener serves `method` on `template`: an
    /// internal operation only. A request that matches no route is refused
    /// too, so the gate answers it exactly as it answers a refused route.
    fn internal_serves(&self, method: &Method, template: Option<&str>) -> bool {
        template.is_some_and(|template| self.internal(method, template) == Some(true))
    }

    /// Whether the edge listener serves `method` on `template`. With
    /// `internal_routes_on_edge: false` it refuses an internal operation, and
    /// any other method of a template whose operations are all internal, so a
    /// 405 does not reveal the route; and a request that matches no route,
    /// unless the reverse proxy answers those, so the gate answers it exactly
    /// as it answers a refused route.
    fn edge_serves(&self, method: &Method, template: Option<&str>) -> bool {
        if self.router.edge_serves_internal {
            return true;
        }
        let Some(template) = template else {
            return self.router.proxy_fallback;
        };
        match self.internal(method, template) {
            Some(internal) => !internal,
            None => !self
                .routes
                .get(template)
                .is_some_and(|methods| methods.values().all(|internal| *internal)),
        }
    }
}

/// Refuse a route the listener the request arrived on does not serve, with
/// the response it gives a path that matches no route: 404, or `503`
/// starting in a start-up router. See the module docs. Layered on the routed
/// router inside the access log and metrics layers, before the `prefix_path`
/// nesting, so the matched route is the declared template.
pub async fn route_surface_gate(
    State(surfaces): State<RouteSurfaces>,
    request: Request,
    next: Next,
) -> Response {
    let template = request
        .extensions()
        .get::<MatchedPath>()
        .is_some()
        .then(|| crate::middleware::common::policy_path(&request));
    let internal = arrived_internal(&request);
    let served = if internal {
        surfaces.internal_serves(request.method(), template.as_deref())
    } else {
        surfaces.edge_serves(request.method(), template.as_deref())
    };
    if served {
        return next.run(request).await;
    }
    tracing::debug!(
        method = %request.method(),
        path = %request.uri().path(),
        listener = if internal { "internal" } else { "edge" },
        "route not served on this listener"
    );
    (surfaces.router.refusal)()
}

/// How many routes a start-up warning names.
const LISTED_ROUTES: usize = 10;

/// The first [`LISTED_ROUTES`] of `routes`, and how many more there are.
fn list_first(routes: &[String]) -> String {
    let listed = routes[..routes.len().min(LISTED_ROUTES)].join(", ");
    match routes.len().saturating_sub(LISTED_ROUTES) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

/// The start-up warning about the raw routes of `router` under the secure
/// profile: gear routes that no operation of `specs` declares, which stay on
/// the edge. `None` without one. `router` holds the routes of the gears only,
/// before the gateway adds its own. Routes are matched by path, not by method:
/// a raw method on a path that an operation declares is not reported.
pub fn raw_edge_routes_warning<'a>(
    router: &Router,
    specs: impl IntoIterator<Item = &'a OperationSpec>,
) -> Option<String> {
    let Some(mut raw) = route_templates(&format!("{router:?}")) else {
        return Some(
            "tls.secure_profile: cannot list the routes of the edge listener, so raw routes, \
             which no OperationSpec declares, are not reported"
                .to_owned(),
        );
    };
    let declared: HashSet<&str> = specs.into_iter().map(|spec| spec.path.as_str()).collect();
    raw.retain(|template| !declared.contains(template.as_str()));
    if raw.is_empty() {
        return None;
    }
    raw.sort_unstable();
    Some(format!(
        "tls.secure_profile: {} raw route(s), which no OperationSpec declares, stay on the edge \
         listener; only the default policy (require_auth_by_default) makes them need a bearer: {}",
        raw.len(),
        list_first(&raw)
    ))
}

/// The route templates in the `Debug` output of a router. axum has no method
/// that lists them, and its `Debug` output does (`RouteId(1): "/path"`).
/// `None` when the output does not have the expected form, for example after
/// an axum upgrade; the output is used for a warning only.
fn route_templates(debug: &str) -> Option<Vec<String>> {
    let (_, mut rest) = debug.split_once("node: Node { paths: {")?;
    let mut templates = Vec::new();
    while !rest.starts_with('}') {
        let (_, literal) = rest.split_once("): \"")?;
        let (template, after) = literal.split_once('"')?;
        templates.push(template.to_owned());
        rest = after.strip_prefix(", ").unwrap_or(after);
    }
    Some(templates)
}

/// The internal listener's settings, resolved and checked at `init`.
#[derive(Clone)]
pub struct InternalListenerSettings {
    addr: SocketAddr,
    tls: Option<Arc<ServerTls>>,
    explicit_advertise: Option<String>,
    prefix: String,
    /// The cap on pending TLS connections; `None` is the listener's default.
    /// Not a setting: tests lower it to reach the cap with few sockets.
    max_handshakes: Option<usize>,
}

impl std::fmt::Debug for InternalListenerSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InternalListenerSettings")
            .field("addr", &self.addr)
            .field("tls", &self.tls.as_ref().map(|tls| tls.bundle().name()))
            .field("explicit_advertise", &self.explicit_advertise)
            .field("prefix", &self.prefix)
            .field("max_handshakes", &self.max_handshakes)
            .finish()
    }
}

/// The secure profile without the internal listener: the edge listener then
/// serves the internal routes and the platform routes, so it is an
/// inter-process listener and gets the profile's listener rule (with mode
/// `none`, a loopback bind). An unparsable `bind_addr` is left to the bind,
/// which fails on it.
fn check_edge_under_secure_profile(mode: BetweenProcesses, bind_addr: &str) -> anyhow::Result<()> {
    let Ok(addr) = bind_addr.parse::<SocketAddr>() else {
        return Ok(());
    };
    if let Some(why) =
        toolkit_security::tls::secure_profile_listener_violation(mode, Some(addr), None)
    {
        anyhow::bail!(
            "api-gateway.config.bind_addr ({addr}) serves the internal routes, since \
             {} is not set: {why}; or set {} on loopback",
            API_GATEWAY_INTERNAL_LISTENER.listen_addr,
            API_GATEWAY_INTERNAL_LISTENER.listen_addr
        );
    }
    Ok(())
}

impl InternalListenerSettings {
    /// Resolve the internal listener of `cfg` against the process TLS
    /// settings, and apply the listener-side rules of ADR-0013 to it and its
    /// advertised URI. `prefix` is the normalized `prefix_path`.
    ///
    /// Without the internal listener the edge serves the internal routes, so
    /// under the secure profile the edge listener is held to the listener
    /// rule instead: with mode `none` it must be bound to loopback (ADR-0013
    /// "Secure installation profile").
    ///
    /// # Errors
    /// `native` without the internal listener, the secure profile with an
    /// edge that serves the internal routes on a routable address, an invalid
    /// `internal_bind_addr`, an `internal_tls` that cannot be built, or a
    /// broken listener or advertise rule. Messages name the setting.
    pub fn resolve(
        cfg: &ApiGatewayConfig,
        tls_context: Option<&ClientTlsContext>,
        prefix: &str,
    ) -> anyhow::Result<Option<Self>> {
        let mode = tls_context.map_or(BetweenProcesses::None, ClientTlsContext::mode);
        check_internal_listener_configured(mode, cfg.internal_bind_addr.is_some())?;
        let Some(raw) = cfg.internal_bind_addr.as_deref() else {
            if tls_context.is_some_and(ClientTlsContext::secure_profile) {
                check_edge_under_secure_profile(mode, &cfg.bind_addr)?;
            }
            return Ok(None);
        };
        let addr: SocketAddr = raw.parse().map_err(|e| {
            anyhow::anyhow!(
                "{}: invalid bind address '{raw}': {e}",
                API_GATEWAY_INTERNAL_LISTENER.listen_addr
            )
        })?;
        let tls = build_listener_tls(
            API_GATEWAY_INTERNAL_LISTENER.tls,
            cfg.internal_tls.as_ref(),
            tls_context,
        )?;
        let settings = Self {
            addr,
            tls,
            explicit_advertise: cfg.internal_advertise_uri.clone(),
            prefix: prefix.to_owned(),
            max_handshakes: None,
        };
        check_listener_tls(
            &API_GATEWAY_INTERNAL_LISTENER,
            &ListenerTlsCheck {
                mode,
                listen_addr: addr,
                advertise_uri: &settings.advertise_uri(addr),
                advertise_explicit: settings.explicit_advertise.is_some(),
                tls: settings.tls.as_deref(),
                secure_profile: tls_context.is_some_and(ClientTlsContext::secure_profile),
            },
        )?;
        if addr.ip().is_unspecified() && settings.explicit_advertise.is_none() {
            anyhow::bail!(
                "{}: must be set when {} is an unspecified address ({addr}): the gears this \
                 gateway hosts are advertised in the service directory at the internal \
                 listener, and an unspecified address is not routable",
                API_GATEWAY_INTERNAL_LISTENER.advertise_uri,
                API_GATEWAY_INTERNAL_LISTENER.listen_addr
            );
        }
        Ok(Some(settings))
    }

    /// The advertised URI: `internal_advertise_uri` verbatim, or the bound
    /// address with the prefix, `https` with TLS.
    fn advertise_uri(&self, bound: SocketAddr) -> String {
        self.explicit_advertise.clone().unwrap_or_else(|| {
            let scheme = if self.tls.is_some() { "https" } else { "http" };
            format!("{scheme}://{bound}{}", self.prefix)
        })
    }

    /// Bind the listener. Returns it with the URI to advertise in the
    /// directory.
    ///
    /// # Errors
    /// The address cannot be bound.
    pub async fn bind(&self) -> anyhow::Result<(InternalSocket, String)> {
        let tcp = TcpListener::bind(self.addr).await.with_context(|| {
            format!(
                "{}: cannot bind {}",
                API_GATEWAY_INTERNAL_LISTENER.listen_addr, self.addr
            )
        })?;
        let bound = tcp.local_addr()?;
        let advertised = self.advertise_uri(bound);
        log_bound(bound, self.tls.as_ref());
        let socket = if let Some(tls) = &self.tls {
            let mut options = TlsListenerOptions::new(INTERNAL_LISTENER_NAME);
            if let Some(max) = self.max_handshakes {
                options = options.with_max_handshakes(max);
            }
            InternalSocket::Tls(TlsListener::new(tcp, Arc::clone(tls), &options)?)
        } else {
            InternalSocket::Plain(tcp)
        };
        Ok((socket, advertised))
    }
}

fn log_bound(bound: SocketAddr, tls: Option<&Arc<ServerTls>>) {
    if let Some(tls) = tls {
        tracing::info!(
            addr = %bound,
            bundle = tls.bundle().name(),
            client_auth = %tls.client_auth(),
            fips = tls.fips(),
            "API gateway internal listener bound with TLS"
        );
    } else {
        tracing::info!(addr = %bound, "API gateway internal listener bound");
    }
}

/// A bound internal listener: plaintext, or TLS (`internal_tls`).
pub enum InternalSocket {
    Plain(TcpListener),
    Tls(TlsListener),
}

/// Serve `router` on the internal listener until `shutdown`; every request
/// carries [`ListenerSurface::Internal`] for the route gate and [`DirectPeer`]
/// for the client address: no reverse proxy stands in front of this listener,
/// so its forwarding headers are the caller's own (`trusted_proxy_hops` is the
/// edge's).
///
/// # Errors
/// The server fails, or the TLS accept loop stopped (the listener then
/// accepts nothing more).
pub async fn serve_internal(
    socket: InternalSocket,
    router: Router,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let router = router
        .layer(Extension(ListenerSurface::Internal))
        .layer(Extension(DirectPeer));
    match socket {
        InternalSocket::Plain(listener) => axum::serve(
            crate::gear::bootstrap::no_delay(listener),
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .map_err(anyhow::Error::from),
        InternalSocket::Tls(listener) => {
            let failure = listener.failure();
            let stop = {
                let failure = failure.clone();
                async move {
                    tokio::select! {
                        () = shutdown.cancelled() => {}
                        () = failure.cancelled() => {}
                    }
                }
            };
            let result = axum::serve(listener, TlsMakeService::new(router))
                .with_graceful_shutdown(stop)
                .await;
            if failure.is_cancelled() {
                anyhow::bail!(
                    "the API gateway internal TLS listener stopped accepting connections"
                );
            }
            result.map_err(anyhow::Error::from)
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "internal_listener_tests.rs"]
mod tests;

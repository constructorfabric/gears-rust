//! The internal listener (ADR-0013, TLS-2b): the edge/internal route split,
//! mTLS on the internal listener, the directory advertise and the auth layers
//! it shares with the edge.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason, WireSecurityContext};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, SanType};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::api::{OperationBuilder, ThrottlingSpec};
use toolkit::config::ConfigProvider;
use toolkit::contracts::ApiGatewayCapability;
use toolkit::lifecycle::ReadySignal;
use toolkit::{ClientHub, Gear, GearCtx, RestHealthcheckRegistry};
use toolkit_contract::runtime::tls::ClientTlsContext;
use toolkit_security::tls::{BetweenProcesses, TlsBundle, TlsBundleSpec};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;
use crate::ApiGateway;

const TENANT_PATH: &str = "/fc/v1/tenant";
const PLATFORM_PATH: &str = "/fc/v1/platform";
const EXPOSED_PATH: &str = "/fc/v1/exposed";
/// OAGW's proxy: a route without an `OperationSpec`.
const RAW_PATH: &str = "/oagw/v1/proxy/{*path}";
const BEARER: &str = "valid-test-token";
const INTERNAL_SECRET: &str = "internal-listener-secret";
const INTERNAL_HEADER: &str = "x-toolkit-internal-token";

// ---------- route classification ----------

fn spec(method: Method, path: &str, exposed: bool, auth: toolkit::api::RouteAuth) -> OperationSpec {
    OperationSpec {
        method,
        path: path.to_owned(),
        operation_id: None,
        summary: None,
        description: None,
        tags: vec![],
        params: vec![],
        request_body: None,
        responses: vec![],
        handler_id: format!("test:{path}"),
        auth,
        credential_header: None,
        exposed,
        throttling: None,
        max_request_body: None,
        allowed_request_content_types: None,
        vendor_extensions: toolkit::api::operation_builder::VendorExtensions::default(),
        license_requirement: None,
        request_timeout: toolkit::api::operation_builder::RouteTimeout::Inherit,
    }
}

fn surfaces(edge_serves_internal: bool) -> RouteSurfaces {
    surfaces_with(edge_serves_internal, false)
}

fn surfaces_with(edge_serves_internal: bool, proxy_fallback: bool) -> RouteSurfaces {
    use toolkit::api::RouteAuth::{Anonymous, Authenticated, Platform};
    let specs = [
        spec(Method::GET, "/a", false, Authenticated),
        spec(Method::POST, "/a", false, Platform),
        spec(Method::GET, "/b", true, Anonymous),
        spec(Method::POST, "/b", false, Authenticated),
    ];
    RouteSurfaces::from_specs(
        &specs,
        GatedRouter {
            edge_serves_internal,
            proxy_fallback,
            refusal: not_found,
        },
    )
}

#[test]
fn the_internal_listener_serves_only_internal_operations() {
    let s = surfaces(true);
    assert!(s.internal_serves(&Method::GET, Some("/a")));
    assert!(s.internal_serves(&Method::POST, Some("/a")));
    // An undeclared HEAD is the declared GET.
    assert!(s.internal_serves(&Method::HEAD, Some("/a")));
    assert!(s.internal_serves(&Method::POST, Some("/b")));
    assert!(!s.internal_serves(&Method::GET, Some("/b")), "exposed");
    assert!(
        !s.internal_serves(&Method::DELETE, Some("/a")),
        "undeclared"
    );
    assert!(
        !s.internal_serves(&Method::GET, Some("/docs")),
        "not an operation"
    );
    assert!(!s.internal_serves(&Method::GET, None), "no matched route");
}

#[test]
fn the_edge_serves_everything_by_default() {
    let s = surfaces(true);
    for (method, path) in [
        (Method::GET, Some("/a")),
        (Method::POST, Some("/a")),
        (Method::GET, Some("/b")),
        (Method::GET, None),
    ] {
        assert!(s.edge_serves(&method, path), "{method} {path:?}");
    }
}

#[test]
fn the_edge_refuses_internal_routes_when_told_to() {
    let s = surfaces(false);
    assert!(!s.edge_serves(&Method::GET, Some("/a")));
    assert!(!s.edge_serves(&Method::HEAD, Some("/a")));
    assert!(!s.edge_serves(&Method::POST, Some("/a")));
    // Another method of an internal-only route would answer 405 and reveal it.
    assert!(!s.edge_serves(&Method::DELETE, Some("/a")));
    assert!(s.edge_serves(&Method::GET, Some("/b")), "exposed");
    assert!(
        !s.edge_serves(&Method::POST, Some("/b")),
        "internal method of a mixed route"
    );
    // A route with an exposed method keeps the 405 of an undeclared one.
    assert!(s.edge_serves(&Method::DELETE, Some("/b")));
    // Gateway routes are not operations.
    assert!(s.edge_serves(&Method::GET, Some("/docs")));
    // A path that matches no route is refused as a refused route is, unless
    // the reverse proxy answers it.
    assert!(!s.edge_serves(&Method::GET, None));
    assert!(surfaces_with(false, true).edge_serves(&Method::GET, None));
}

// ---------- configuration ----------

#[test]
fn internal_settings_without_internal_bind_addr_are_refused() {
    for (key, value) in [
        ("internal_advertise_uri", json!("https://fc-internal:8443")),
        ("internal_tls", json!({"bundle": "internal"})),
        ("internal_allow_loopback_advertise", json!(true)),
        ("internal_routes_on_edge", json!(false)),
    ] {
        let cfg: ApiGatewayConfig =
            serde_json::from_value(json!({"bind_addr": "127.0.0.1:0", key: value})).unwrap();
        let err = cfg.validate_internal_listener().unwrap_err();
        assert!(
            err.contains(key) && err.contains("internal_bind_addr"),
            "{err}"
        );
    }
    let cfg: ApiGatewayConfig = serde_json::from_value(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:0",
        "internal_routes_on_edge": false,
    }))
    .unwrap();
    cfg.validate_internal_listener().unwrap();
    let default: ApiGatewayConfig =
        serde_json::from_value(json!({"bind_addr": "127.0.0.1:0"})).unwrap();
    assert!(default.internal_routes_on_edge);
    assert!(default.internal_bind_addr.is_none());
    assert!(
        serde_json::from_value::<ApiGatewayConfig>(json!({
            "bind_addr": "127.0.0.1:0",
            "internal_bind_addr": "127.0.0.1:0",
            "internal_tls": {"bundle": "internal", "min_version": "tls13"},
        }))
        .is_err(),
        "internal_tls has the closed shape of oop_http.tls"
    );
}

#[test]
fn native_refuses_flight_control_without_its_internal_listener() {
    let pki = Pki::new();
    let native = pki.context(BetweenProcesses::Native);
    let cfg: ApiGatewayConfig =
        serde_json::from_value(json!({"bind_addr": "0.0.0.0:8080"})).unwrap();
    let err = InternalListenerSettings::resolve(&cfg, Some(&native), "").unwrap_err();
    assert!(
        err.to_string()
            .contains("api-gateway.config.internal_bind_addr"),
        "{err}"
    );
    // Without the process TLS settings (no `tls` section), the mode is `none`.
    assert!(
        InternalListenerSettings::resolve(&cfg, None, "")
            .unwrap()
            .is_none()
    );
}

#[test]
fn the_internal_advertise_follows_the_listener_rules() {
    let pki = Pki::new();
    let none = pki.context(BetweenProcesses::None);
    let resolve = |config: serde_json::Value| {
        let cfg: ApiGatewayConfig = serde_json::from_value(config).unwrap();
        InternalListenerSettings::resolve(&cfg, Some(&none), "/cf")
    };
    // The default is https with TLS, with the prefix.
    let tls = resolve(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:8443",
        "internal_allow_loopback_advertise": true,
        "internal_tls": {"bundle": "internal", "client_auth": "required"},
    }))
    .unwrap()
    .unwrap();
    let bound = "127.0.0.1:8443".parse().unwrap();
    assert_eq!(tls.advertise_uri(bound), "https://127.0.0.1:8443/cf");
    let plain = resolve(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:8443",
        "internal_allow_loopback_advertise": true,
    }))
    .unwrap()
    .unwrap();
    assert_eq!(plain.advertise_uri(bound), "http://127.0.0.1:8443/cf");
    // An http advertise with TLS is refused, as for oop_http.
    let err = resolve(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:8443",
        "internal_advertise_uri": "http://127.0.0.1:8443",
        "internal_allow_loopback_advertise": true,
        "internal_tls": {"bundle": "internal"},
    }))
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.contains("api-gateway.config.internal_advertise_uri") && err.contains("https"),
        "{err}"
    );
    // An undefined bundle is refused.
    let err = resolve(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:8443",
        "internal_tls": {"bundle": "nope"},
    }))
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("internal_tls.bundle"),
        "{err:#}"
    );
}

/// The rules `oop_http.advertise_uri` has: shape, and no host that another
/// host cannot reach.
#[test]
fn the_internal_advertise_uri_is_refused_when_malformed_or_unreachable() {
    let resolve = |bind: &str, uri: Option<&str>, allow_loopback: bool| {
        let cfg: ApiGatewayConfig = serde_json::from_value(json!({
            "bind_addr": "0.0.0.0:8080",
            "internal_bind_addr": bind,
            "internal_advertise_uri": uri,
            "internal_allow_loopback_advertise": allow_loopback,
        }))
        .unwrap();
        InternalListenerSettings::resolve(&cfg, None, "")
    };
    let wildcard = "0.0.0.0:8443";
    // Shape: refused whatever the loopback setting.
    for (uri, why) in [
        ("ftp://fc-internal:8443", "scheme must be http or https"),
        ("fc-internal:8443", "scheme must be http or https"),
        ("/internal", "not a valid URL"),
        ("https://", "not a valid URL"),
        ("https://user:hunter2@fc-internal:8443", "userinfo"),
        ("http://0.0.0.0:8443", "unspecified address"),
        ("http://[::]:8443", "unspecified address"),
        ("http://0:8443", "unspecified address"),
    ] {
        for allow_loopback in [false, true] {
            let err = resolve(wildcard, Some(uri), allow_loopback).unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains("api-gateway.config.internal_advertise_uri") && err.contains(why),
                "{uri}: {err}"
            );
            assert!(!err.contains("hunter2"), "{err}");
        }
    }
    // A loopback host, derived from the bind or explicit: only for a
    // single-host installation.
    for (bind, uri) in [
        ("127.0.0.1:8443", None),
        ("[::1]:8443", None),
        (wildcard, Some("http://127.0.0.1:8443")),
        (wildcard, Some("http://[::1]:8443")),
        (wildcard, Some("http://[::ffff:127.0.0.1]:8443")),
        (wildcard, Some("https://localhost:8443")),
        (wildcard, Some("https://LOCALHOST.:8443")),
        // Other spellings of 127.0.0.1 that a client dials as such.
        (wildcard, Some("http://127.1:8443")),
        (wildcard, Some("http://2130706433:8443")),
        (wildcard, Some("http://0x7f.0.0.1:8443")),
        (wildcard, Some("http://0177.0.0.1:8443")),
        (wildcard, Some("http://127.0.0.1.:8443")),
    ] {
        let err = resolve(bind, uri, false).unwrap_err().to_string();
        assert!(
            err.contains("is a loopback/unspecified address")
                && err.contains("internal_allow_loopback_advertise"),
            "{bind} {uri:?}: {err}"
        );
        assert!(
            resolve(bind, uri, true).unwrap().is_some(),
            "{bind} {uri:?}"
        );
    }
    // A loopback bind behind a routable advertised host needs no opt-in.
    assert!(
        resolve("127.0.0.1:8443", Some("https://fc-internal:8443"), false)
            .unwrap()
            .is_some()
    );
}

// ---------- start-up warnings ----------

fn warnings(mode: BetweenProcesses, profile: bool, on_edge: bool, exposed: bool) -> Vec<String> {
    use toolkit::api::RouteAuth::{Anonymous, Authenticated, Platform};
    let mut specs = vec![
        spec(Method::POST, "/orders/v1/orders", false, Authenticated),
        spec(Method::GET, "/orders/v1/orders", false, Authenticated),
        spec(Method::GET, "/a/v1/platform", false, Platform),
    ];
    if exposed {
        specs.push(spec(Method::GET, "/license/v1/check", true, Anonymous));
    }
    let split = RouteSplit {
        mode,
        secure_profile: profile,
        edge_serves_internal: on_edge && !profile,
    };
    route_split_warnings(&specs, split)
}

#[test]
fn the_secure_profile_warns_about_the_routes_it_takes_off_the_edge() {
    let warned = warnings(BetweenProcesses::Native, true, true, false);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("does not serve 3 internal route(s)"));
    assert!(
        warned[0].ends_with("GET /a/v1/platform, GET /orders/v1/orders, POST /orders/v1/orders"),
        "{warned:?}"
    );
    // The list is bounded.
    let specs: Vec<_> = (10..22)
        .map(|i| {
            let auth = toolkit::api::RouteAuth::Authenticated;
            spec(Method::GET, &format!("/r{i}"), false, auth)
        })
        .collect();
    let listed = list_routes(&specs.iter().collect::<Vec<_>>());
    assert!(
        listed.starts_with("GET /r10, ") && listed.ends_with("GET /r19 and 2 more"),
        "{listed}"
    );
}

#[test]
fn native_warns_while_the_edge_still_serves_internal_routes() {
    let warned = warnings(BetweenProcesses::Native, false, true, false);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].contains("still serves 3 internal route(s) until tls.secure_profile"),
        "{warned:?}"
    );
    // The operator took them off the edge, or the mode asks for no TLS.
    assert!(warnings(BetweenProcesses::Native, false, false, false).is_empty());
    assert!(warnings(BetweenProcesses::None, false, true, false).is_empty());
}

#[test]
fn exposed_routes_missing_on_the_advertised_listener_are_warned_about() {
    let warned = warnings(BetweenProcesses::None, false, true, true);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].contains("does not serve their 1 exposed route(s)")
            && warned[0].ends_with("GET /license/v1/check"),
        "{warned:?}"
    );
}

// ---------- the gateway with an internal listener ----------

/// An installation CA, a foreign CA and bundle files.
struct Pki {
    dir: tempfile::TempDir,
    ca: CertifiedIssuer<'static, KeyPair>,
    foreign: CertifiedIssuer<'static, KeyPair>,
}

fn issuer(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, format!("{name} test CA"));
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

impl Pki {
    fn new() -> Self {
        drop(toolkit_security::tls::configured_provider().install_default());
        let pki = Self {
            dir: tempfile::tempdir().unwrap(),
            ca: issuer("installation"),
            foreign: issuer("foreign"),
        };
        std::fs::write(pki.path("ca.crt"), pki.ca.pem()).unwrap();
        pki.write_server_leaf(&["fc-internal.gears.svc"]);
        pki
    }

    /// Write a new server identity for `names` and 127.0.0.1.
    fn write_server_leaf(&self, names: &[&str]) {
        let key = KeyPair::generate().unwrap();
        let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
        let mut params = CertificateParams::new(names).unwrap();
        params
            .subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
        let cert = params.signed_by(&key, &self.ca).unwrap();
        std::fs::write(self.path("tls.crt"), cert.pem()).unwrap();
        std::fs::write(self.path("tls.key"), key.serialize_pem()).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn bundle(name: &str, cert: Option<&Path>, key: Option<&Path>, ca: &Path) -> Arc<TlsBundle> {
        let spec = TlsBundleSpec::new(
            cert.map(Path::to_path_buf),
            key.map(Path::to_path_buf),
            Some(ca.to_path_buf()),
        )
        .with_reload_interval(Duration::ZERO);
        TlsBundle::load(name, spec).unwrap()
    }

    /// The process TLS settings: the server bundle as `internal`.
    fn context(&self, mode: BetweenProcesses) -> ClientTlsContext {
        let server = Self::bundle(
            "internal",
            Some(&self.path("tls.crt")),
            Some(&self.path("tls.key")),
            &self.path("ca.crt"),
        );
        let mut bundles = BTreeMap::new();
        bundles.insert("internal".to_owned(), server);
        ClientTlsContext::new(mode, bundles, None).unwrap()
    }

    /// A client that trusts the installation CA and presents a certificate
    /// of the installation CA (`Some(false)`), the foreign CA (`Some(true)`)
    /// or none.
    fn client(&self, identity: Option<bool>) -> toolkit_http::HttpClient {
        let (cert, key) = match identity {
            None => (None, None),
            Some(foreign) => {
                let issuer = if foreign { &self.foreign } else { &self.ca };
                let name = if foreign { "foreign" } else { "worker" };
                let key = KeyPair::generate().unwrap();
                let cert = CertificateParams::new(vec!["worker".to_owned()])
                    .unwrap()
                    .signed_by(&key, issuer)
                    .unwrap();
                let (cert_path, key_path) = (
                    self.path(&format!("{name}.crt")),
                    self.path(&format!("{name}.key")),
                );
                std::fs::write(&cert_path, cert.pem()).unwrap();
                std::fs::write(&key_path, key.serialize_pem()).unwrap();
                (Some(cert_path), Some(key_path))
            }
        };
        let bundle = Self::bundle(
            "client",
            cert.as_deref(),
            key.as_deref(),
            &self.path("ca.crt"),
        );
        toolkit_http::HttpClientBuilder::new()
            .retry(None)
            .timeout(Duration::from_secs(5))
            .tls_bundle(bundle)
            .build()
            .unwrap()
    }
}

struct JsonConfig(serde_json::Value);

impl ConfigProvider for JsonConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

/// Accepts [`BEARER`] only.
fn accepting_authn() -> Arc<MockAuthNResolver> {
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(|request| {
        Ok(if request.bearer_token.expose_secret() == BEARER {
            MockAuthNResolver::authenticated(WireSecurityContext::new(
                Uuid::new_v4(),
                Uuid::new_v4(),
                vec![],
            ))
        } else {
            MockAuthNResolver::rejected(RejectionReason::Invalid)
        })
    });
    Arc::new(mock)
}

/// The gateway config: auth on, the platform plane on a shared secret, docs
/// on, the internal listener on loopback (a single-host installation), an
/// IP-keyed zone that tracks one address and refuses any other, with `extra`
/// merged in.
fn gateway_config(extra: &serde_json::Value) -> serde_json::Value {
    let mut config = json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:0",
        "internal_allow_loopback_advertise": true,
        "enable_docs": true,
        "auth_disabled": false,
        "require_auth_by_default": true,
        "internal_auth": {"provider": "shared_secret", "secret": INTERNAL_SECRET},
        "rate_limit_zones": {
            THROTTLE_ZONE: {
                "rate_limit": "1000/s",
                "burst_limit": 1000,
                "response_status_code": 429,
                "key": {"type": "ip"},
                "max_keys": 1,
            },
        },
    });
    if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            config.insert(key.clone(), value.clone());
        }
    }
    config
}

async fn gear_ctx(config: serde_json::Value, tls: Option<ClientTlsContext>) -> GearCtx {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthNResolverApi>(accepting_authn());
    toolkit::context::GearContextBuilder::new(
        Uuid::new_v4(),
        Arc::new(JsonConfig(json!({ "api-gateway": { "config": config } }))),
        hub,
        CancellationToken::new(),
    )
    .with_client_tls(tls)
    .for_gear("api-gateway")
    .await
    .unwrap()
}

const IP_PATH: &str = "/fc/v1/ip";
const THROTTLED_PATH: &str = "/fc/v1/throttled";
const THROTTLE_ZONE: &str = "per_address";

/// An internal tenant route, an internal platform route, an exposed route, an
/// internal anonymous route that reports the resolved client address and one
/// throttled by it.
fn register_routes(router: Router, gw: &ApiGateway) -> Router {
    let router = OperationBuilder::get(THROTTLED_PATH)
        .operation_id("fc.throttled")
        .anonymous()
        .with_throttling(ThrottlingSpec {
            rate_limit_zone: Some(THROTTLE_ZONE.to_owned()),
            ..ThrottlingSpec::default()
        })
        .handler(|| async { "admitted" })
        .text_response(StatusCode::OK, "OK", "text/plain")
        .register(router, gw);
    let router = OperationBuilder::get(IP_PATH)
        .operation_id("fc.ip")
        .anonymous()
        .handler(
            |ip: Option<axum::Extension<toolkit::http::ClientIp>>| async move {
                ip.map_or_else(|| "none".to_owned(), |ip| ip.0.0.to_string())
            },
        )
        .text_response(StatusCode::OK, "OK", "text/plain")
        .register(router, gw);
    let router = OperationBuilder::get(TENANT_PATH)
        .operation_id("fc.tenant")
        .authenticated()
        .no_license_required()
        .handler(|| async { "tenant" })
        .text_response(StatusCode::OK, "OK", "text/plain")
        .register(router, gw);
    let router = OperationBuilder::get(PLATFORM_PATH)
        .operation_id("fc.platform")
        .platform_authenticated()
        .no_license_required()
        .handler(|| async { "platform" })
        .text_response(StatusCode::OK, "OK", "text/plain")
        .register(router, gw);
    OperationBuilder::get(EXPOSED_PATH)
        .operation_id("fc.exposed")
        .anonymous()
        .exposed()
        .handler(|| async { "exposed" })
        .text_response(StatusCode::OK, "OK", "text/plain")
        .register(router, gw)
}

/// A running gateway on the staged path Flight Control uses
/// (`rest_bootstrap`, then `rest_finalize`): the edge router and the
/// published directory endpoint, which is the internal listener's.
struct Running {
    gw: Arc<ApiGateway>,
    edge: Router,
    endpoint: String,
}

impl Running {
    async fn start(config: serde_json::Value, tls: Option<ClientTlsContext>) -> Self {
        let ctx = gear_ctx(config, tls).await;
        let gw = Arc::new(ApiGateway::default());
        let health = Arc::new(RestHealthcheckRegistry::new());
        let base = gw
            .rest_bootstrap(&ctx, Arc::clone(&health), CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        gw.init(&ctx).await.unwrap();
        gw.post_init(&ctx).await.unwrap();
        let router = register_routes(base, &gw);
        let edge = gw.rest_finalize(&ctx, router, health).unwrap();
        let endpoint = gw.bound_endpoint().expect("internal endpoint published");
        Self { gw, edge, endpoint }
    }

    async fn edge_get(&self, path: &str, headers: &[(&str, &str)]) -> axum::response::Response {
        let mut request = Request::builder().uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.edge
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn edge_status(&self, path: &str, bearer: Option<&str>) -> StatusCode {
        let mut request = Request::builder().uri(path);
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        self.edge
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    async fn stop(self) {
        self.gw.rest_shutdown_bootstrap().await.unwrap();
    }
}

async fn status(
    client: &toolkit_http::HttpClient,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<StatusCode, toolkit_http::HttpError> {
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    Ok(request.send().await?.status())
}

const TLS_REQUIRED: &str = r#"{"internal_tls": {"bundle": "internal", "client_auth": "required"}}"#;

#[tokio::test]
async fn the_internal_listener_serves_internal_routes_over_mtls() {
    let pki = Pki::new();
    let config = gateway_config(&serde_json::from_str(TLS_REQUIRED).unwrap());
    let running = Running::start(config, Some(pki.context(BetweenProcesses::None))).await;
    let base = running.endpoint.clone();
    assert!(base.starts_with("https://127.0.0.1:"), "{base}");

    let worker = pki.client(Some(false));
    let bearer = format!("Bearer {BEARER}");
    assert_eq!(
        status(
            &worker,
            &format!("{base}{TENANT_PATH}"),
            &[("authorization", &bearer)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        status(
            &worker,
            &format!("{base}{PLATFORM_PATH}"),
            &[(INTERNAL_HEADER, INTERNAL_SECRET)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    // No edge route is served on the internal listener.
    for path in [
        EXPOSED_PATH,
        "/docs",
        "/openapi.json",
        "/healthz",
        "/readyz",
        "/nope",
    ] {
        assert_eq!(
            status(&worker, &format!("{base}{path}"), &[])
                .await
                .unwrap(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    // `client_auth: required` refuses a client without a certificate and one
    // from another CA during the handshake.
    for identity in [None, Some(true)] {
        let refused = status(
            &pki.client(identity),
            &format!("{base}{PLATFORM_PATH}"),
            &[],
        )
        .await;
        assert!(refused.is_err(), "{identity:?}: {refused:?}");
    }
    running.stop().await;
}

/// ADR-0013 "Failure behaviour": one peer address holds at most a quarter of
/// the listener's pending connections, so connections from `::1` that never
/// send a TLS byte do not lock out a worker on another address.
#[tokio::test]
async fn idle_connections_of_one_peer_do_not_starve_a_worker() {
    // The listener's limit of pending connections: low, so that the flood
    // stays within the descriptor limit of a default shell.
    const PENDING: usize = 32;

    // `[::]` accepts no IPv4 connection there.
    if cfg!(windows) {
        return;
    }
    let pki = Pki::new();
    let cfg: ApiGatewayConfig = serde_json::from_value(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "[::]:0",
        "internal_advertise_uri": "https://fc-internal.gears.svc:8443",
        "internal_tls": {"bundle": "internal", "client_auth": "required"},
    }))
    .unwrap();
    let context = pki.context(BetweenProcesses::None);
    let mut settings = InternalListenerSettings::resolve(&cfg, Some(&context), "")
        .unwrap()
        .unwrap();
    settings.max_handshakes = Some(PENDING);
    // The port is read from the bound listener: one picked beforehand can
    // meanwhile go to another process on 127.0.0.1, which then gets the calls.
    let (socket, _) = settings.bind().await.unwrap();
    let InternalSocket::Tls(listener) = &socket else {
        panic!("a TLS listener");
    };
    let port = axum::serve::Listener::local_addr(listener).unwrap().port();
    let router = Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
    let stop = CancellationToken::new();
    let serve = tokio::spawn(serve_internal(socket, router, stop.clone()));
    let url = format!("https://127.0.0.1:{port}/ping");
    // A new client each time, so each call needs a new handshake.
    let call = async |when: &str| match status(&pki.client(Some(false)), &url, &[]).await {
        Ok(status) => assert_eq!(status, StatusCode::OK, "{when}"),
        Err(err) => panic!("{when}: the worker was refused: {err:?}"),
    };
    call("before the flood").await;

    let mut idle = Vec::with_capacity(PENDING);
    for _ in 0..PENDING {
        let connection = tokio::net::TcpStream::connect(("::1", port)).await;
        idle.push(connection.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    call("during the flood").await;

    drop(idle);
    stop.cancel();
    serve.await.unwrap().unwrap();
}

/// ADR-0013 "Recommended split": a gear-facing bundle that also trusts the
/// CA of an external gateway, and an `internal` bundle that does not. The same
/// gateway certificate passes a listener on the first and is refused by the
/// internal listener on the second.
#[tokio::test]
async fn split_bundles_keep_a_gateway_certificate_off_the_internal_listener() {
    let pki = Pki::new();
    std::fs::write(
        pki.path("ca-with-gateway.crt"),
        format!("{}{}", pki.ca.pem(), pki.foreign.pem()),
    )
    .unwrap();
    let (cert, key) = (pki.path("tls.crt"), pki.path("tls.key"));
    let bundles = || {
        [
            ("internal", "ca.crt"),
            ("gear-facing", "ca-with-gateway.crt"),
        ]
        .into_iter()
        .map(|(name, ca)| {
            let bundle = Pki::bundle(name, Some(&cert), Some(&key), &pki.path(ca));
            (name.to_owned(), bundle)
        })
        .collect::<BTreeMap<_, _>>()
    };
    let start = |bundle: &str| {
        let tls = json!({"internal_tls": {"bundle": bundle, "client_auth": "required"}});
        let context = ClientTlsContext::new(BetweenProcesses::None, bundles(), None).unwrap();
        Running::start(gateway_config(&tls), Some(context))
    };
    let gear_facing = start("gear-facing").await;
    let internal = start("internal").await;

    let (worker, gateway) = (pki.client(Some(false)), pki.client(Some(true)));
    let headers = [(INTERNAL_HEADER, INTERNAL_SECRET)];
    let call = async |client, running: &Running| {
        let url = format!("{}{PLATFORM_PATH}", running.endpoint);
        status(client, &url, &headers).await
    };
    // Control: the gateway certificate is good where its CA is trusted.
    assert_eq!(call(&gateway, &gear_facing).await.unwrap(), StatusCode::OK);
    assert_eq!(call(&worker, &gear_facing).await.unwrap(), StatusCode::OK);
    assert_eq!(call(&worker, &internal).await.unwrap(), StatusCode::OK);
    // The valid platform token does not help: the handshake fails first.
    let refused = call(&gateway, &internal).await;
    assert!(refused.is_err(), "{refused:?}");

    gear_facing.stop().await;
    internal.stop().await;
}

#[tokio::test]
async fn the_internal_router_keeps_the_auth_layers_of_the_edge() {
    let pki = Pki::new();
    let config = gateway_config(&serde_json::from_str(TLS_REQUIRED).unwrap());
    let running = Running::start(config, Some(pki.context(BetweenProcesses::None))).await;
    let base = running.endpoint.clone();
    let worker = pki.client(Some(false));

    // A platform route without, or with a wrong, internal token.
    for headers in [vec![], vec![(INTERNAL_HEADER, "wrong")]] {
        assert_eq!(
            status(&worker, &format!("{base}{PLATFORM_PATH}"), &headers)
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED,
            "{headers:?}"
        );
    }
    // A tenant route without, or with a wrong, bearer.
    for headers in [vec![], vec![("authorization", "Bearer wrong")]] {
        assert_eq!(
            status(&worker, &format!("{base}{TENANT_PATH}"), &headers)
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED,
            "{headers:?}"
        );
    }
    // A client certificate is not a platform identity (ADR-0013).
    assert_eq!(
        status(
            &worker,
            &format!("{base}{PLATFORM_PATH}"),
            &[("authorization", &format!("Bearer {BEARER}"))]
        )
        .await
        .unwrap(),
        StatusCode::UNAUTHORIZED
    );
    running.stop().await;
}

#[tokio::test]
async fn the_edge_serves_internal_routes_by_default() {
    let pki = Pki::new();
    let config = gateway_config(&serde_json::from_str(TLS_REQUIRED).unwrap());
    let running = Running::start(config, Some(pki.context(BetweenProcesses::None))).await;
    assert_eq!(
        running.edge_status(TENANT_PATH, Some(BEARER)).await,
        StatusCode::OK
    );
    assert_eq!(
        running.edge_status(PLATFORM_PATH, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        running.edge_status(EXPOSED_PATH, None).await,
        StatusCode::OK
    );
    assert_eq!(running.edge_status("/healthz", None).await, StatusCode::OK);
    assert_eq!(
        running.edge_status("/openapi.json", None).await,
        StatusCode::OK
    );
    running.stop().await;
}

#[tokio::test]
async fn the_edge_drops_internal_routes_when_told_to() {
    let pki = Pki::new();
    let mut extra: serde_json::Value = serde_json::from_str(TLS_REQUIRED).unwrap();
    extra["internal_routes_on_edge"] = json!(false);
    let running = Running::start(
        gateway_config(&extra),
        Some(pki.context(BetweenProcesses::None)),
    )
    .await;
    // 404 before auth: neither the route nor its auth plane shows.
    assert_eq!(
        running.edge_status(TENANT_PATH, Some(BEARER)).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        running.edge_status(TENANT_PATH, None).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        running.edge_status(PLATFORM_PATH, None).await,
        StatusCode::NOT_FOUND
    );
    // External clients and probes still reach the edge.
    assert_eq!(
        running.edge_status(EXPOSED_PATH, None).await,
        StatusCode::OK
    );
    assert_eq!(running.edge_status("/healthz", None).await, StatusCode::OK);
    assert_eq!(running.edge_status("/readyz", None).await, StatusCode::OK);
    // The internal listener still serves them.
    let worker = pki.client(Some(false));
    assert_eq!(
        status(
            &worker,
            &format!("{}{PLATFORM_PATH}", running.endpoint),
            &[(INTERNAL_HEADER, INTERNAL_SECRET)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    running.stop().await;
}

/// The secure installation profile (`tls.secure_profile`) drops the internal
/// routes from the edge, whatever `internal_routes_on_edge` says (it defaults
/// to `true`): they answer 404 there, while external clients and the probes
/// still reach the edge and the internal listener serves them over mTLS.
#[tokio::test]
async fn under_the_secure_profile_the_edge_drops_internal_routes() {
    let pki = Pki::new();
    let mut extra: serde_json::Value = serde_json::from_str(TLS_REQUIRED).unwrap();
    extra["internal_routes_on_edge"] = json!(true);
    let running = Running::start(
        gateway_config(&extra),
        Some(
            pki.context(BetweenProcesses::Native)
                .with_secure_profile(true),
        ),
    )
    .await;
    for path in [TENANT_PATH, PLATFORM_PATH] {
        assert_eq!(
            running.edge_status(path, Some(BEARER)).await,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        running.edge_status(EXPOSED_PATH, None).await,
        StatusCode::OK
    );
    assert_eq!(running.edge_status("/healthz", None).await, StatusCode::OK);
    assert_eq!(running.edge_status("/readyz", None).await, StatusCode::OK);
    let worker = pki.client(Some(false));
    assert_eq!(
        status(
            &worker,
            &format!("{}{PLATFORM_PATH}", running.endpoint),
            &[(INTERNAL_HEADER, INTERNAL_SECRET)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    running.stop().await;
}

/// ADR-0013 "Confirmation": under the profile with mode `none`, a separate
/// loopback internal listener permits a public edge, which then does not serve
/// the internal routes.
#[tokio::test]
async fn strict_none_permits_a_public_edge_beside_a_loopback_internal_listener() {
    let pki = Pki::new();
    let running = Running::start(
        gateway_config(&json!({"bind_addr": "0.0.0.0:0"})),
        Some(
            pki.context(BetweenProcesses::None)
                .with_secure_profile(true),
        ),
    )
    .await;
    for path in [TENANT_PATH, PLATFORM_PATH] {
        assert_eq!(
            running.edge_status(path, Some(BEARER)).await,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        running.edge_status(EXPOSED_PATH, None).await,
        StatusCode::OK
    );
    assert!(
        running.endpoint.starts_with("http://127.0.0.1:"),
        "{}",
        running.endpoint
    );
    assert_eq!(
        status(
            &pki.client(None),
            &format!("{}{PLATFORM_PATH}", running.endpoint),
            &[(INTERNAL_HEADER, INTERNAL_SECRET)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    running.stop().await;
}

/// The edge `OpenAPI` document lists the operations the edge serves.
#[tokio::test]
async fn the_edge_openapi_leaves_out_the_internal_routes_it_does_not_serve() {
    #[derive(serde::Serialize, utoipa::ToSchema)]
    struct InternalOnly {
        nested: InternalNested,
    }
    #[derive(serde::Serialize, utoipa::ToSchema)]
    struct InternalNested {
        value: String,
    }
    #[derive(serde::Serialize, utoipa::ToSchema)]
    struct ExposedOuter {
        nested: ExposedNested,
    }
    #[derive(serde::Serialize, utoipa::ToSchema)]
    struct ExposedNested {
        value: String,
    }
    impl toolkit::api::api_dto::ResponseApiDto for InternalOnly {}
    impl toolkit::api::api_dto::ResponseApiDto for ExposedOuter {}

    let pki = Pki::new();
    for (profile, on_edge, internal_listed) in [
        (false, true, true),
        (false, false, false),
        (true, true, false),
    ] {
        let config = gateway_config(&json!({"internal_routes_on_edge": on_edge}));
        let tls = pki
            .context(BetweenProcesses::None)
            .with_secure_profile(profile);
        let ctx = gear_ctx(config, Some(tls)).await;
        let gw = Arc::new(ApiGateway::default());
        gw.init(&ctx).await.unwrap();
        gw.post_init(&ctx).await.unwrap();
        let router = register_routes(Router::new(), &gw);
        let router = OperationBuilder::get("/fc/v1/internal-dto")
            .authenticated()
            .no_license_required()
            .handler(|| async { "{}" })
            .json_response_with_schema::<InternalOnly>(&*gw, StatusCode::OK, "OK")
            .register(router, &*gw);
        let router = OperationBuilder::get("/fc/v1/exposed-dto")
            .anonymous()
            .exposed()
            .handler(|| async { "{}" })
            .json_response_with_schema::<ExposedOuter>(&*gw, StatusCode::OK, "OK")
            .register(router, &*gw);
        let edge = gw
            .rest_finalize(&ctx, router, Arc::new(RestHealthcheckRegistry::new()))
            .unwrap();
        let response = edge
            .oneshot(
                Request::builder()
                    .uri("/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let case = format!("profile {profile}, on edge {on_edge}");
        for path in [TENANT_PATH, PLATFORM_PATH, "/fc/v1/internal-dto"] {
            assert_eq!(
                doc["paths"].get(path).is_some(),
                internal_listed,
                "{case}: {path}"
            );
        }
        for path in [EXPOSED_PATH, "/fc/v1/exposed-dto"] {
            assert!(doc["paths"].get(path).is_some(), "{case}: {path}");
        }
        let schemas = &doc["components"]["schemas"];
        for name in ["InternalOnly", "InternalNested"] {
            assert_eq!(
                schemas.get(name).is_some(),
                internal_listed,
                "{case}: {name}"
            );
        }
        for name in ["ExposedOuter", "ExposedNested"] {
            assert!(schemas.get(name).is_some(), "{case}: {name}");
        }
    }
}

/// Collects the WARN messages logged on this thread.
#[derive(Clone, Default)]
struct Warnings(Arc<std::sync::Mutex<Vec<String>>>);

impl Warnings {
    /// Capture until the guard is dropped. The extra dispatcher keeps
    /// tracing-core from caching `never` for a callsite another test hit
    /// first (see `keep_interest_shared` in `tests/access_log_tests.rs`).
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        use tracing_subscriber::layer::SubscriberExt as _;
        static SHARED: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
    }

    fn containing(&self, text: &str) -> Vec<String> {
        let logged = self.0.lock().unwrap();
        logged
            .iter()
            .filter(|line| line.contains(text))
            .cloned()
            .collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            #[allow(clippy::use_debug)]
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                write!(self.0, "{field}={value:?} ").unwrap();
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut line = Line(String::new());
            event.record(&mut line);
            self.0.lock().unwrap().push(line.0);
        }
    }
}

/// The warnings are logged once per start, and a gear route without an
/// `OperationSpec` once, when the internal listener first refuses it.
#[tokio::test]
async fn start_up_and_raw_routes_are_warned_about_once() {
    let warnings = Warnings::default();
    let _guard = warnings.capture();

    let pki = Pki::new();
    let config = gateway_config(&json!({"prefix_path": "/cf"}));
    let tls = pki
        .context(BetweenProcesses::None)
        .with_secure_profile(true);
    let ctx = gear_ctx(config, Some(tls)).await;
    let gw = Arc::new(ApiGateway::default());
    let health = Arc::new(RestHealthcheckRegistry::new());
    let base = gw
        .rest_bootstrap(&ctx, Arc::clone(&health), CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    gw.init(&ctx).await.unwrap();
    gw.post_init(&ctx).await.unwrap();
    gw.rest_finalize_bootstrap(&ctx, base.clone(), Arc::clone(&health))
        .unwrap();
    assert!(warnings.containing("route(s)").is_empty(), "not final yet");
    let router = register_routes(base, &gw).route(RAW_PATH, axum::routing::any(|| async { "raw" }));
    let edge = gw.rest_finalize(&ctx, router, health).unwrap();
    assert_eq!(warnings.containing("tls.secure_profile: the edge").len(), 1);
    assert_eq!(warnings.containing("exposed route(s)").len(), 1);

    let on_internal = |path: &'static str| {
        let mut request = Request::builder().uri(path).body(Body::empty()).unwrap();
        request.extensions_mut().insert(ListenerSurface::Internal);
        edge.clone().oneshot(request)
    };
    // Gateway routes, exposed routes and unknown paths are not raw routes.
    for path in ["/cf/healthz", "/cf/docs", "/cf/fc/v1/exposed", "/cf/nope"] {
        let response = on_internal(path).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    assert!(warnings.containing("without an OperationSpec").is_empty());
    for path in ["/cf/oagw/v1/proxy/a", "/cf/oagw/v1/proxy/b"] {
        let response = on_internal(path).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let raw = warnings.containing("without an OperationSpec");
    assert_eq!(raw.len(), 1, "{raw:?}");
    assert!(raw[0].contains(RAW_PATH), "{raw:?}");
    gw.rest_shutdown_bootstrap().await.unwrap();
}

/// The gateway must not start without the listener the directory advertises.
#[tokio::test]
async fn a_failed_internal_bind_stops_start_up() {
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = gateway_config(&json!({
        "internal_bind_addr": taken.local_addr().unwrap().to_string(),
    }));
    let refused = |err: anyhow::Error| {
        let err = format!("{err:#}");
        assert!(
            err.contains("api-gateway.config.internal_bind_addr: cannot bind"),
            "{err}"
        );
    };

    // The staged path.
    let ctx = gear_ctx(config.clone(), None).await;
    let gw = Arc::new(ApiGateway::default());
    let health = Arc::new(RestHealthcheckRegistry::new());
    refused(
        gw.rest_bootstrap(&ctx, health, CancellationToken::new())
            .await
            .unwrap_err(),
    );
    assert!(gw.bound_endpoint().is_none());

    // The direct path: `serve` fails before it signals ready.
    let ctx = gear_ctx(config, None).await;
    let gw = Arc::new(ApiGateway::default());
    gw.init(&ctx).await.unwrap();
    gw.post_init(&ctx).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    refused(
        Arc::clone(&gw)
            .serve(CancellationToken::new(), ReadySignal::from_sender(tx))
            .await
            .unwrap_err(),
    );
    assert!(rx.await.is_err(), "ready was signalled");
    assert!(gw.bound_endpoint().is_none());
}

/// ADR-0013 "Confirmation": under `native` a plaintext directory endpoint on
/// another host fails `init`, instead of being retried behind a ready gateway.
#[tokio::test]
async fn native_refuses_a_plaintext_directory_endpoint_at_init() {
    let pki = Pki::new();
    let init = async |endpoint: &str| {
        let config = gateway_config(&json!({
            "gateway_proxy": {"enabled": true, "directory_endpoint": endpoint},
        }));
        let ctx = gear_ctx(config, Some(pki.context(BetweenProcesses::Native))).await;
        ApiGateway::default().init(&ctx).await
    };
    for endpoint in ["http://grpc-hub.gears.svc:50051", "http://localhost:50051"] {
        let err = format!("{:#}", init(endpoint).await.unwrap_err());
        assert!(
            err.contains("gateway_proxy: ") && err.contains("native"),
            "{endpoint}: {err}"
        );
    }
    init("https://grpc-hub.gears.svc:50051").await.unwrap();
}

/// Under the secure profile every edge route without a declared auth
/// requirement needs a bearer, so the two settings that turn that off stop
/// start-up, in every mode. Without the profile they are accepted.
#[tokio::test]
async fn the_secure_profile_requires_the_default_bearer_check() {
    let pki = Pki::new();
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Native,
        BetweenProcesses::Mesh,
    ] {
        for (key, unsafe_value) in [("auth_disabled", true), ("require_auth_by_default", false)] {
            for profile in [true, false] {
                let mut extra: serde_json::Value = serde_json::from_str(TLS_REQUIRED).unwrap();
                extra[key] = json!(unsafe_value);
                let tls = pki.context(mode).with_secure_profile(profile);
                let ctx = gear_ctx(gateway_config(&extra), Some(tls)).await;
                let started = ApiGateway::default().init(&ctx).await;
                if !profile {
                    started.unwrap();
                    continue;
                }
                let err = started.unwrap_err().to_string();
                assert!(
                    err.starts_with(&format!("api-gateway.config.{key}: `{unsafe_value}`"))
                        && err.contains("tls.secure_profile"),
                    "{mode}: {err}"
                );
            }
        }
    }
}

/// The start-up warning names the routes that no operation declares. It reads
/// them from the `Debug` output of the router: this test fails if an axum
/// upgrade changes it.
#[test]
fn raw_routes_are_listed_from_the_router() {
    let gw = ApiGateway::default();
    let specs = |gw: &ApiGateway| -> Vec<OperationSpec> {
        gw.openapi_registry
            .operation_specs
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    };
    assert_eq!(raw_edge_routes_warning(&Router::new(), &[]), None);
    let declared = register_routes(Router::new(), &gw);
    assert_eq!(raw_edge_routes_warning(&declared, &specs(&gw)), None);

    let raw = || axum::routing::any(|| async { "raw" });
    let router = declared
        .route("/z/{id}", raw())
        .merge(Router::new().route(RAW_PATH, raw()))
        .layer(axum::Extension(1_u8))
        .fallback(|| async { "fallback" });
    let warning = raw_edge_routes_warning(&router, &specs(&gw)).unwrap();
    assert!(
        warning.contains("tls.secure_profile: 2 raw route(s)")
            && warning.ends_with(&format!(": {RAW_PATH}, /z/{{id}}")),
        "{warning}"
    );

    // The list is bounded.
    let many = (10..22).fold(Router::new(), |router, i| {
        router.route(&format!("/r{i}"), raw())
    });
    let warning = raw_edge_routes_warning(&many, &[]).unwrap();
    assert!(
        warning.contains(" 12 raw route(s)") && warning.ends_with("/r19 and 2 more"),
        "{warning}"
    );

    assert_eq!(route_templates("Router { routes: [] }"), None);
}

/// Under the secure profile a raw route stays on the edge, needs a bearer
/// there and is named in a start-up warning; the internal listener does not
/// serve it. Without the profile there is no warning.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_raw_route_stays_on_the_edge_behind_the_bearer_check() {
    let raw_path = RAW_PATH.replace("{*path}", "a");
    for profile in [false, true] {
        let pki = Pki::new();
        let config = gateway_config(&serde_json::from_str(TLS_REQUIRED).unwrap());
        let tls = pki
            .context(BetweenProcesses::Native)
            .with_secure_profile(profile);
        let ctx = gear_ctx(config, Some(tls)).await;
        let gw = Arc::new(ApiGateway::default());
        let health = Arc::new(RestHealthcheckRegistry::new());
        gw.init(&ctx).await.unwrap();
        gw.post_init(&ctx).await.unwrap();
        let base = gw
            .rest_prepare(&ctx, Router::new(), Arc::clone(&health))
            .unwrap();
        let router =
            register_routes(base, &gw).route(RAW_PATH, axum::routing::any(|| async { "raw" }));
        let edge = gw.rest_finalize(&ctx, router, health).unwrap();
        assert_eq!(logs_contain("tls.secure_profile: 1 raw route(s)"), profile);
        assert_eq!(logs_contain(RAW_PATH), profile);

        let call = |bearer: Option<&str>, internal: bool| {
            let mut request = Request::builder().uri(&raw_path);
            if let Some(bearer) = bearer {
                request = request.header("authorization", format!("Bearer {bearer}"));
            }
            let mut request = request.body(Body::empty()).unwrap();
            if internal {
                request.extensions_mut().insert(ListenerSurface::Internal);
            }
            edge.clone().oneshot(request)
        };
        for (bearer, internal, expected) in [
            (None, false, StatusCode::UNAUTHORIZED),
            (Some(BEARER), false, StatusCode::OK),
            (Some(BEARER), true, StatusCode::NOT_FOUND),
        ] {
            assert_eq!(
                call(bearer, internal).await.unwrap().status(),
                expected,
                "profile {profile}, bearer {bearer:?}, internal {internal}"
            );
        }
    }
}

/// The listener rule of the secure profile for the internal listener:
/// `client_auth: optional` is refused, and with mode `none` a listener that
/// is not bound to loopback.
#[test]
fn the_secure_profile_refuses_internal_listeners() {
    let pki = Pki::new();
    let resolve = |mode: BetweenProcesses, config: serde_json::Value| {
        let cfg: ApiGatewayConfig = serde_json::from_value(config).unwrap();
        let context = pki.context(mode).with_secure_profile(true);
        InternalListenerSettings::resolve(&cfg, Some(&context), "")
    };
    let err = resolve(
        BetweenProcesses::None,
        json!({
            "bind_addr": "127.0.0.1:0",
            "internal_bind_addr": "127.0.0.1:8443",
            "internal_allow_loopback_advertise": true,
            "internal_tls": {"bundle": "internal", "client_auth": "optional"},
        }),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("`client_auth: optional`"),
        "{err:#}"
    );
    let err = resolve(
        BetweenProcesses::None,
        json!({
            "bind_addr": "127.0.0.1:0",
            "internal_bind_addr": "0.0.0.0:8443",
            "internal_advertise_uri": "http://fc-internal.gears.svc:8443",
        }),
    )
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.contains("api-gateway.config.internal_bind_addr"),
        "{err}"
    );
    assert!(err.contains("bound to a loopback address"), "{err}");
    resolve(
        BetweenProcesses::Native,
        json!({
            "bind_addr": "0.0.0.0:8080",
            "internal_bind_addr": "0.0.0.0:8443",
            "internal_advertise_uri": "https://fc-internal.gears.svc:8443",
            "internal_tls": {"bundle": "internal", "client_auth": "required"},
        }),
    )
    .unwrap()
    .unwrap();
}

/// Without the internal listener the edge serves the internal routes, so the
/// profile with mode `none` holds the edge to a loopback bind.
#[test]
fn the_secure_profile_refuses_internal_routes_on_a_routable_edge() {
    let pki = Pki::new();
    let resolve = |profile: bool, mode: BetweenProcesses, bind: &str| {
        let cfg: ApiGatewayConfig = serde_json::from_value(json!({"bind_addr": bind})).unwrap();
        let context = pki.context(mode).with_secure_profile(profile);
        InternalListenerSettings::resolve(&cfg, Some(&context), "")
    };
    let err = format!(
        "{:#}",
        resolve(true, BetweenProcesses::None, "0.0.0.0:8080").unwrap_err()
    );
    assert!(
        err.contains("api-gateway.config.bind_addr (0.0.0.0:8080)"),
        "{err}"
    );
    assert!(err.contains("bound to a loopback address"), "{err}");
    assert!(
        resolve(true, BetweenProcesses::None, "127.0.0.1:8080")
            .unwrap()
            .is_none()
    );
    assert!(
        resolve(true, BetweenProcesses::Mesh, "0.0.0.0:8080")
            .unwrap()
            .is_none()
    );
    assert!(
        resolve(false, BetweenProcesses::None, "0.0.0.0:8080")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_directory_advertises_the_explicit_internal_uri() {
    let pki = Pki::new();
    let mut extra: serde_json::Value = serde_json::from_str(TLS_REQUIRED).unwrap();
    extra["advertise_uri"] = json!("http://127.0.0.1:8087");
    extra["internal_advertise_uri"] = json!("https://fc-internal.gears.svc:8443");
    let running = Running::start(
        gateway_config(&extra),
        Some(pki.context(BetweenProcesses::None)),
    )
    .await;
    assert_eq!(running.endpoint, "https://fc-internal.gears.svc:8443");
    running.stop().await;
}

/// The host of the advertised URI is compared with each reloaded leaf: one
/// that no longer names it is logged, once, and served all the same.
#[tokio::test]
async fn a_reloaded_leaf_without_the_advertised_host_warns() {
    const WARNING: &str = "has no SAN for the advertised host";

    let warnings = Warnings::default();
    let _guard = warnings.capture();
    let pki = Pki::new();
    let bundle = Pki::bundle(
        "internal",
        Some(&pki.path("tls.crt")),
        Some(&pki.path("tls.key")),
        &pki.path("ca.crt"),
    );
    let bundles = BTreeMap::from([("internal".to_owned(), Arc::clone(&bundle))]);
    let context = ClientTlsContext::new(BetweenProcesses::Native, bundles, None).unwrap();
    let cfg: ApiGatewayConfig = serde_json::from_value(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "127.0.0.1:0",
        "internal_advertise_uri": "https://fc-internal.gears.svc:8443",
        "internal_tls": {"bundle": "internal", "client_auth": "required"},
    }))
    .unwrap();
    let settings = InternalListenerSettings::resolve(&cfg, Some(&context), "")
        .unwrap()
        .unwrap();
    let (socket, _) = settings.bind().await.unwrap();
    let InternalSocket::Tls(listener) = &socket else {
        panic!("a TLS listener");
    };
    let bound = axum::serve::Listener::local_addr(listener).unwrap();
    let stop = CancellationToken::new();
    let serve = tokio::spawn(serve_internal(socket, Router::new(), stop.clone()));
    let handshake = async || {
        // A new client, so a new connection.
        let client = pki.client(Some(false));
        status(&client, &format!("https://{bound}/"), &[])
            .await
            .unwrap()
    };

    pki.write_server_leaf(&["fc-internal.gears.svc"]);
    bundle.reload_if_changed(std::time::SystemTime::now());
    handshake().await;
    assert!(warnings.containing(WARNING).is_empty());

    pki.write_server_leaf(&["another.gears.svc"]);
    bundle.reload_if_changed(std::time::SystemTime::now());
    for _ in 0..2 {
        handshake().await;
    }
    let warned = warnings.containing(WARNING);
    assert_eq!(warned.len(), 1, "once per reload: {warned:?}");
    assert!(warned[0].contains("fc-internal.gears.svc"), "{warned:?}");
    assert!(warned[0].contains(INTERNAL_LISTENER_NAME), "{warned:?}");
    stop.cancel();
    serve.await.unwrap().unwrap();
}

/// The direct `serve` path, plaintext: the internal listener is advertised
/// with `http` and serves internal routes; the edge keeps its own.
#[tokio::test]
async fn a_plaintext_internal_listener_serves_internal_routes() {
    let config = gateway_config(&json!({"prefix_path": "/cf"}));
    let ctx = gear_ctx(config, None).await;
    let gw = Arc::new(ApiGateway::default());
    let health = Arc::new(RestHealthcheckRegistry::new());
    gw.init(&ctx).await.unwrap();
    gw.post_init(&ctx).await.unwrap();
    let base = gw
        .rest_prepare(&ctx, Router::new(), Arc::clone(&health))
        .unwrap();
    let router = register_routes(base, &gw);
    drop(gw.rest_finalize(&ctx, router, health).unwrap());

    let cancel = CancellationToken::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let serve = tokio::spawn(Arc::clone(&gw).serve(cancel.clone(), ReadySignal::from_sender(tx)));
    rx.await.unwrap();
    let endpoint = gw.bound_endpoint().unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"), "{endpoint}");
    assert!(
        endpoint.ends_with("/cf"),
        "the prefix is part of the base URL: {endpoint}"
    );

    let client = toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    assert_eq!(
        status(
            &client,
            &format!("{endpoint}{PLATFORM_PATH}"),
            &[(INTERNAL_HEADER, INTERNAL_SECRET)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        status(&client, &format!("{endpoint}{PLATFORM_PATH}"), &[])
            .await
            .unwrap(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&client, &format!("{endpoint}{EXPOSED_PATH}"), &[])
            .await
            .unwrap(),
        StatusCode::NOT_FOUND
    );

    cancel.cancel();
    serve.await.unwrap().unwrap();
}

/// A worker calling Flight Control while it restarts gets the retryable 503
/// starting response from the internal listener, as from the edge, and not a
/// 404 for a route that is not attached yet.
#[tokio::test]
async fn the_internal_listener_answers_503_during_start_up() {
    let config = gateway_config(&json!({}));
    let ctx = gear_ctx(config, None).await;
    let gw = Arc::new(ApiGateway::default());
    let health = Arc::new(RestHealthcheckRegistry::new());
    let base = gw
        .rest_bootstrap(&ctx, Arc::clone(&health), CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    let endpoint = gw.bound_endpoint().unwrap();
    let client = toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let starting = |path: &'static str| {
        let client = client.clone();
        let url = format!("{endpoint}{path}");
        async move {
            let response = client.get(&url).send().await.unwrap();
            (
                response.status(),
                response.headers().get("retry-after").cloned(),
                response.headers().get("content-type").cloned(),
            )
        }
    };

    // Probes only. A probe, which the internal listener does not serve, is
    // answered as a route that is not attached yet.
    let (code, retry, _) = starting(PLATFORM_PATH).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert!(retry.is_some(), "Retry-After");
    assert_eq!(starting("/healthz").await, starting(PLATFORM_PATH).await);

    // System routes attached, application routes not yet.
    gw.init(&ctx).await.unwrap();
    gw.rest_finalize_bootstrap(&ctx, base, Arc::clone(&health))
        .unwrap();
    let (code, retry, _) = starting(TENANT_PATH).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert!(retry.is_some(), "Retry-After");
    assert_eq!(starting("/healthz").await, starting(TENANT_PATH).await);

    gw.rest_shutdown_bootstrap().await.unwrap();
}

/// `trusted_proxy_hops` is the edge's: a caller reaching the internal
/// listener directly cannot pick its client address (and IP throttle bucket)
/// with forwarding headers.
#[tokio::test]
async fn the_internal_listener_ignores_forwarding_headers() {
    let config = gateway_config(&json!({"trusted_proxy_hops": 1}));
    let running = Running::start(config, None).await;
    let client = toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut request = client.get(&format!("{}{IP_PATH}", running.endpoint));
    for (name, value) in [
        ("x-forwarded-for", "203.0.113.7"),
        ("x-real-ip", "203.0.113.8"),
        ("forwarded", "for=203.0.113.9"),
    ] {
        request = request.header(name, value);
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "127.0.0.1");

    // The edge, behind its one trusted proxy, still takes the forwarded address.
    let edge = running
        .edge_get(IP_PATH, &[("x-forwarded-for", "203.0.113.7")])
        .await;
    let body = axum::body::to_bytes(edge.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"203.0.113.7");
    running.stop().await;
}

/// An IP-keyed throttling zone keys a request on the internal listener on the
/// socket peer: rotating the forwarding headers does not buy a new bucket. The
/// zone tracks one address, so a second key is a refusal, without any timing.
#[tokio::test]
async fn internal_throttling_keys_on_the_socket_peer() {
    let config = gateway_config(&json!({"trusted_proxy_hops": 1}));
    let running = Running::start(config, None).await;
    let client = toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("{}{THROTTLED_PATH}", running.endpoint);
    for ip in ["203.0.113.1", "203.0.113.2"] {
        let headers = [("x-forwarded-for", ip), ("x-real-ip", ip)];
        let status = status(&client, &url, &headers).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{ip}");
    }

    // The listeners share the zone. The edge takes the address from its trusted
    // proxy, which shows that the tracked key is the peer of the calls above.
    for (ip, expected) in [
        ("127.0.0.1", StatusCode::OK),
        ("203.0.113.1", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let response = running
            .edge_get(THROTTLED_PATH, &[("x-forwarded-for", ip)])
            .await;
        assert_eq!(response.status(), expected, "{ip}");
    }
    running.stop().await;
}

#[test]
fn an_unspecified_internal_bind_needs_an_advertised_uri() {
    let cfg: ApiGatewayConfig = serde_json::from_value(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "0.0.0.0:8443",
    }))
    .unwrap();
    for mode in [BetweenProcesses::None, BetweenProcesses::Mesh] {
        let context = ClientTlsContext::new(mode, BTreeMap::new(), None).unwrap();
        let err = InternalListenerSettings::resolve(&cfg, Some(&context), "").unwrap_err();
        assert!(
            err.to_string()
                .contains("api-gateway.config.internal_advertise_uri: must be set"),
            "{mode}: {err}"
        );
    }
    let cfg: ApiGatewayConfig = serde_json::from_value(json!({
        "bind_addr": "127.0.0.1:0",
        "internal_bind_addr": "0.0.0.0:8443",
        "internal_advertise_uri": "http://fc-internal:8443",
    }))
    .unwrap();
    assert!(
        InternalListenerSettings::resolve(&cfg, None, "")
            .unwrap()
            .is_some()
    );
}

/// With `prefix_path`, both listeners serve under it and the edge still drops
/// the internal routes when told to.
#[tokio::test]
async fn the_route_split_holds_under_a_prefix() {
    let config = gateway_config(&json!({"prefix_path": "/cf", "internal_routes_on_edge": false}));
    let running = Running::start(config, None).await;
    assert!(running.endpoint.ends_with("/cf"), "{}", running.endpoint);
    let edge = |path: &'static str| running.edge_status(path, Some(BEARER));
    assert_eq!(edge("/cf/fc/v1/tenant").await, StatusCode::NOT_FOUND);
    assert_eq!(edge("/cf/fc/v1/exposed").await, StatusCode::OK);
    assert_eq!(edge("/cf/healthz").await, StatusCode::OK);
    let client = toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let bearer = format!("Bearer {BEARER}");
    let on_internal = |path: &'static str| {
        let url = format!("{}{path}", running.endpoint);
        let client = client.clone();
        let bearer = bearer.clone();
        async move {
            status(&client, &url, &[("authorization", &bearer)])
                .await
                .unwrap()
        }
    };
    assert_eq!(on_internal(TENANT_PATH).await, StatusCode::OK);
    assert_eq!(on_internal(EXPOSED_PATH).await, StatusCode::NOT_FOUND);
    running.stop().await;
}

/// With the reverse proxy on, unmatched requests reach the proxy fallback on
/// the edge only; the internal listener never proxies. The process runs in
/// `mesh`, which keeps the plaintext directory endpoint allowed in a FIPS
/// build too (its default refuses plaintext under `none`).
#[tokio::test]
async fn the_internal_listener_does_not_proxy() {
    let config = gateway_config(&json!({
        "gateway_proxy": {"enabled": true, "directory_endpoint": "http://127.0.0.1:1"},
    }));
    let mesh = ClientTlsContext::new(BetweenProcesses::Mesh, BTreeMap::new(), None).unwrap();
    let running = Running::start(config, Some(mesh)).await;
    let edge = running
        .edge_get(
            "/orders/v1/orders",
            &[("authorization", &format!("Bearer {BEARER}"))],
        )
        .await;
    assert_eq!(edge.status(), StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(edge.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("no upstream route registered"),
        "the proxy fallback answers on the edge"
    );
    let client = toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let internal = client
        .get(&format!("{}/orders/v1/orders", running.endpoint))
        .header("authorization", &format!("Bearer {BEARER}"))
        .send()
        .await
        .unwrap();
    assert_eq!(internal.status(), StatusCode::NOT_FOUND);
    let body = match internal.text().await {
        Ok(body) => body,
        Err(toolkit_http::HttpError::HttpStatus { body_preview, .. }) => body_preview,
        Err(other) => panic!("{other}"),
    };
    assert!(
        !body.contains("no upstream route registered"),
        "the gate answers on the internal listener, not the proxy: {body}"
    );
    // Internal routes are served beside the proxy.
    assert_eq!(
        status(
            &client,
            &format!("{}{PLATFORM_PATH}", running.endpoint),
            &[(INTERNAL_HEADER, INTERNAL_SECRET)]
        )
        .await
        .unwrap(),
        StatusCode::OK
    );
    running.stop().await;
}

/// What a caller can compare between two responses: the status, the header
/// names, the content type and the body, without the per-request `trace_id`
/// and the request path in `instance`.
async fn shape(
    response: axum::response::Response,
) -> (StatusCode, Vec<String>, Option<String>, serde_json::Value) {
    let status = response.status();
    let mut names: Vec<String> = response
        .headers()
        .keys()
        .map(|name| name.as_str().to_owned())
        .filter(|name| name != "content-length" && name != "date")
        .collect();
    names.sort();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        let mut body: serde_json::Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
        if let Some(object) = body.as_object_mut() {
            object.remove("trace_id");
            object.remove("instance");
        }
        body
    };
    (status, names, content_type, body)
}

impl Running {
    /// A request to the final router as it arrives on `listener`.
    async fn on(
        &self,
        listener: Option<ListenerSurface>,
        path: &str,
        bearer: bool,
    ) -> axum::response::Response {
        let mut request = Request::builder().uri(path);
        if bearer {
            request = request.header("authorization", format!("Bearer {BEARER}"));
        }
        let mut request = request.body(Body::empty()).unwrap();
        if let Some(listener) = listener {
            request.extensions_mut().insert(listener);
        }
        self.edge.clone().oneshot(request).await.unwrap()
    }
}

/// A refused route and a path that matches no route get the same answer, so
/// a listener does not reveal the routes it refuses: on the edge with
/// `internal_routes_on_edge: false` and on the internal listener, with and
/// without `prefix_path`, with and without credentials.
#[tokio::test]
async fn a_refused_route_looks_like_an_unknown_path() {
    for prefix in ["", "/cf"] {
        let config = gateway_config(&json!({
            "prefix_path": prefix,
            "internal_routes_on_edge": false,
        }));
        let running = Running::start(config, None).await;
        let at = |path: &str| format!("{prefix}{path}");
        for (listener, refused) in [
            (None, TENANT_PATH),
            (None, PLATFORM_PATH),
            (Some(ListenerSurface::Internal), EXPOSED_PATH),
        ] {
            for bearer in [true, false] {
                let refused = shape(running.on(listener, &at(refused), bearer).await).await;
                let unknown = shape(running.on(listener, &at("/fc/v1/nope"), bearer).await).await;
                assert_eq!(
                    refused.0,
                    StatusCode::NOT_FOUND,
                    "{prefix} {listener:?} {bearer}"
                );
                assert_eq!(refused, unknown, "{prefix} {listener:?} bearer {bearer}");
            }
        }
        // The served routes still answer.
        assert_eq!(
            running.on(None, &at(EXPOSED_PATH), false).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            running
                .on(Some(ListenerSurface::Internal), &at(TENANT_PATH), true)
                .await
                .status(),
            StatusCode::OK
        );
        running.stop().await;
    }
}

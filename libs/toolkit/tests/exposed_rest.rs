//! `#[toolkit::provides(expose = [rest])]` from the macro through the gear
//! registry to both hosts. A binary of its own: exposing a contract is a
//! process-wide `inventory` submission.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use http::{Request, StatusCode};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl, OperationBuilder, RestRegistrar};
use toolkit::contracts::{
    ApiGatewayCapability, Gear, OpenApiRegistry, RestApiCapability, SystemCapability,
};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit::{ClientHub, ConfigProvider, GearCtx, RestHealthcheckRegistry};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::ir::binding::{
    HttpBindingIr, HttpFieldBinding, HttpMethod, HttpMethodBindingIr, StreamFraming,
};
use toolkit_contract::policy::PolicyStack;
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;

const BOUND: Duration = Duration::from_secs(10);

/// A contract with a generated server.
#[toolkit::contract(gear = "quotes", version = "v1")]
pub trait QuotesApi: Send + Sync {
    /// The quote of `name`.
    #[idempotency(SafeRead)]
    async fn quote(&self, ctx: SecurityContext, name: String) -> Result<String, CanonicalError>;
}

/// A contract whose server the provider writes.
#[toolkit::contract(gear = "quotes", version = "v1")]
pub trait DraftsApi: Send + Sync {
    /// The draft of `name`.
    #[idempotency(SafeRead)]
    async fn draft(&self, ctx: SecurityContext, name: String) -> Result<String, CanonicalError>;
}

struct Local;

#[async_trait]
impl QuotesApi for Local {
    async fn quote(&self, _ctx: SecurityContext, name: String) -> Result<String, CanonicalError> {
        Ok(format!("quote of {name}"))
    }
}

#[async_trait]
impl DraftsApi for Local {
    async fn draft(&self, _ctx: SecurityContext, name: String) -> Result<String, CanonicalError> {
        Ok(format!("draft of {name}"))
    }
}

fn binding(base_path: &str, method: &str) -> HttpBindingIr {
    HttpBindingIr {
        base_path: base_path.to_owned(),
        methods: vec![HttpMethodBindingIr {
            method_name: method.to_owned(),
            http_method: HttpMethod::Get,
            path_template: "/{name}".to_owned(),
            field_bindings: vec![HttpFieldBinding::Path {
                field: "name".to_owned(),
                param: "name".to_owned(),
            }],
            retryable: true,
            streaming: false,
            stream_framing: StreamFraming::default(),
            optional: false,
        }],
    }
}

/// `GET path` answering with `answer(name)`.
fn add_route<F, Fut>(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    (path, id): (&str, &str),
    answer: F,
) -> Router
where
    F: Fn(String) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<String, CanonicalError>> + Send + 'static,
{
    OperationBuilder::get(path)
        .operation_id(id)
        .anonymous()
        .handler(move |axum::extract::Path(name): axum::extract::Path<String>| answer(name))
        .json_response(StatusCode::OK, "")
        .register(router, openapi)
}

// What `#[toolkit::contract(rest(...))]` generates in an SDK crate; this crate
// has no `rest-server` feature to generate it under.
impl RestRegistrar for dyn QuotesApi {
    fn http_binding() -> HttpBindingIr {
        binding("/quotes/v1", "quote")
    }

    fn register_routes(
        service: Arc<Self>,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Router {
        add_route(
            router,
            openapi,
            ("/quotes/v1/{name}", "quote"),
            move |name| {
                let service = Arc::clone(&service);
                async move { service.quote(SecurityContext::anonymous(), name).await }
            },
        )
    }
}

fn drafts_binding() -> HttpBindingIr {
    binding("/drafts/v1", "draft")
}

/// A provider-written registrar.
#[allow(clippy::unnecessary_wraps)]
fn register_drafts(
    _ctx: &GearCtx,
    router: Router,
    openapi: &dyn OpenApiRegistry,
    service: Arc<dyn DraftsApi>,
) -> anyhow::Result<Router> {
    Ok(add_route(
        router,
        openapi,
        ("/drafts/v1/{name}", "draft"),
        move |name| {
            let service = Arc::clone(&service);
            async move { service.draft(SecurityContext::anonymous(), name).await }
        },
    ))
}

#[allow(clippy::unnecessary_wraps)]
fn quotes(_ctx: &GearCtx, _policies: Arc<PolicyStack>) -> anyhow::Result<Arc<dyn QuotesApi>> {
    Ok(Arc::new(Local))
}

#[allow(clippy::unnecessary_wraps)]
fn drafts(_ctx: &GearCtx, _policies: Arc<PolicyStack>) -> anyhow::Result<Arc<dyn DraftsApi>> {
    Ok(Arc::new(Local))
}

/// Exposes one of its two contracts.
#[toolkit::provides(contract = [
    QuotesApi(local = quotes, expose = [rest]),
    DraftsApi(local = drafts),
])]
struct QuotesGear;

#[async_trait]
impl Gear for QuotesGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.wire_quotes_api(ctx).await?;
        self.wire_drafts_api(ctx).await
    }
}

impl SystemCapability for QuotesGear {}

/// Exposes a contract through its own registrar.
#[toolkit::provides(
    contract = DraftsApi,
    local = drafts,
    expose = [rest],
    rest_registrar = register_drafts,
    rest_binding_fn = drafts_binding
)]
struct DraftsGear;

#[async_trait]
impl Gear for DraftsGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.wire_drafts_api(ctx).await
    }
}

/// Forgets to wire its contract.
#[toolkit::provides(contract = QuotesApi, local = quotes, expose = [rest])]
struct UnwiredGear;

#[async_trait]
impl Gear for UnwiredGear {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Hand-written routes only.
struct ManualGear {
    path: &'static str,
    id: &'static str,
}

#[async_trait]
impl Gear for ManualGear {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

impl RestApiCapability for ManualGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        Ok(add_route(
            router,
            openapi,
            (self.path, self.id),
            |name| async move { Ok(format!("manual {name}")) },
        ))
    }
}

/// Adds a layer to the router it is given, as gears with per-gear state do.
struct LayeredGear;

#[async_trait]
impl Gear for LayeredGear {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

impl RestApiCapability for LayeredGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let router = add_route(
            router,
            openapi,
            ("/layered/{name}", "layered"),
            |name| async move { Ok(name) },
        );
        Ok(router.layer(axum::middleware::map_response(
            |mut response: axum::response::Response| async move {
                let mark = http::HeaderValue::from_static("yes");
                response.headers_mut().insert("x-layered", mark);
                response
            },
        )))
    }
}

/// A gateway that keeps the finished router instead of listening.
struct Gateway {
    openapi: OpenApiRegistryImpl,
    /// Serve the system group's routes before the application group starts.
    staged: bool,
    router: Mutex<Option<Router>>,
    done: tokio::sync::Notify,
}

#[async_trait]
impl Gear for Gateway {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl ApiGatewayCapability for Gateway {
    async fn rest_bootstrap(
        &self,
        _ctx: &GearCtx,
        _health: Arc<RestHealthcheckRegistry>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<Option<Router>> {
        Ok(self.staged.then(Router::new))
    }

    fn rest_finalize_bootstrap(
        &self,
        _ctx: &GearCtx,
        _router: Router,
        _health: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn rest_prepare(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _health: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<Router> {
        Ok(router)
    }

    fn rest_finalize(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _health: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<Router> {
        *self.router.lock() = Some(router.clone());
        self.done.notify_one();
        Ok(router)
    }

    fn as_registry(&self) -> &dyn OpenApiRegistry {
        &self.openapi
    }

    /// The host waits for an address to advertise; there is no directory here
    /// to advertise it in.
    fn bound_endpoint(&self) -> Option<String> {
        Some("http://127.0.0.1:1".to_owned())
    }
}

struct NoConfig;
impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, _name: &str) -> Option<&serde_json::Value> {
        None
    }
}

fn runtime(builder: RegistryBuilder, cancel: &CancellationToken) -> HostRuntime {
    HostRuntime::new(
        builder.build_topo_sorted().unwrap(),
        Arc::new(NoConfig),
        DbOptions::None,
        Arc::new(ClientHub::new()),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    )
}

/// The routes and `OpenAPI` paths the in-process gateway publishes, or why the
/// process did not start.
async fn publish(
    staged: bool,
    register: impl FnOnce(&mut RegistryBuilder),
) -> Result<(Router, Vec<String>), String> {
    let gateway = Arc::new(Gateway {
        openapi: OpenApiRegistryImpl::new(),
        staged,
        router: Mutex::new(None),
        done: tokio::sync::Notify::new(),
    });
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta("gateway", &[], gateway.clone());
    builder.register_rest_host_with_meta("gateway", gateway.clone());
    register(&mut builder);

    let cancel = CancellationToken::new();
    let mut running = tokio::spawn(runtime(builder, &cancel).run_gear_phases());
    tokio::select! {
        () = gateway.done.notified() => {}
        ended = &mut running => {
            let error = ended.unwrap().expect_err("ended before publication");
            assert!(gateway.router.lock().is_none(), "published despite {error:#}");
            return Err(format!("{error:#}"));
        }
        () = tokio::time::sleep(BOUND) => panic!("startup did not finish"),
    }
    cancel.cancel();
    tokio::time::timeout(BOUND, running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let document = gateway
        .openapi
        .build_openapi(&OpenApiInfo::default())
        .unwrap();
    let router = gateway.router.lock().take().unwrap();
    Ok((router, document.paths.paths.keys().cloned().collect()))
}

async fn get(router: &Router, path: &str) -> (StatusCode, String) {
    let response = router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn manual(builder: &mut RegistryBuilder, name: &'static str, path: &'static str, id: &'static str) {
    let gear = Arc::new(ManualGear { path, id });
    builder.register_core_with_meta(name, &[], gear.clone());
    builder.register_rest_with_meta(name, gear);
}

#[tokio::test]
async fn only_exposed_contracts_are_published() {
    let (router, documented) = publish(false, |builder| {
        builder.register_core_with_meta("quotes", &[], Arc::new(QuotesGear));
        manual(builder, "manual", "/manual/{name}", "manual");
    })
    .await
    .unwrap();

    let quote = get(&router, "/quotes/v1/acme").await;
    assert_eq!(quote, (StatusCode::OK, "quote of acme".to_owned()));
    // Provided by the same gear, without `expose`.
    let draft = get(&router, "/drafts/v1/acme").await;
    assert_eq!(draft.0, StatusCode::NOT_FOUND);
    let manual = get(&router, "/manual/acme").await;
    assert_eq!(manual, (StatusCode::OK, "manual acme".to_owned()));
    assert_eq!(documented, ["/manual/{name}", "/quotes/v1/{name}"]);
}

/// Exposing a contract does not narrow the layer of a hand-written gear: it
/// covers every route registered before it, by whichever gear.
#[tokio::test]
async fn a_hand_written_layer_keeps_covering_earlier_gears() {
    let (router, _) = publish(false, |builder| {
        builder.register_core_with_meta("quotes", &[], Arc::new(QuotesGear));
        manual(builder, "manual", "/manual/{name}", "manual");
        let gear = Arc::new(LayeredGear);
        builder.register_core_with_meta("layered", &["quotes", "manual"], gear.clone());
        builder.register_rest_with_meta("layered", gear);
        let gear = Arc::new(ManualGear {
            path: "/later/{name}",
            id: "later",
        });
        builder.register_core_with_meta("later", &["layered"], gear.clone());
        builder.register_rest_with_meta("later", gear);
    })
    .await
    .unwrap();

    for (path, covered) in [
        ("/quotes/v1/acme", true),
        ("/manual/acme", true),
        ("/layered/acme", true),
        ("/later/acme", false),
    ] {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let layered = response.headers().contains_key("x-layered");
        assert_eq!(layered, covered, "{path}");
    }
}

#[tokio::test]
async fn a_custom_registrar_serves_the_contract() {
    let (router, documented) = publish(false, |builder| {
        builder.register_core_with_meta("drafts", &[], Arc::new(DraftsGear));
    })
    .await
    .unwrap();
    let draft = get(&router, "/drafts/v1/acme").await;
    assert_eq!(draft, (StatusCode::OK, "draft of acme".to_owned()));
    assert_eq!(documented, ["/drafts/v1/{name}"]);
}

#[tokio::test]
async fn a_collision_with_another_gear_stops_startup() {
    for (path, id, expected) in [
        (
            "/quotes/v1/{name}",
            "manual",
            "duplicate REST route `GET /quotes/v1/{name}`",
        ),
        (
            "/quotes/v1/{other}",
            "manual",
            "duplicate REST route `GET /quotes/v1/",
        ),
        (
            "/manual/{name}",
            "quote",
            "duplicate REST operation id `quote`",
        ),
    ] {
        let error = publish(false, |builder| {
            builder.register_core_with_meta("quotes", &[], Arc::new(QuotesGear));
            manual(builder, "manual", path, id);
        })
        .await
        .unwrap_err();
        assert!(error.contains(expected), "{path}: {error}");
        assert!(
            error.contains("gear `quotes`") && error.contains("gear `manual`"),
            "{error}"
        );
    }
}

/// The system group publishes first; the application group still sees its
/// routes.
#[tokio::test]
async fn a_collision_across_startup_groups_stops_startup() {
    let system = |builder: &mut RegistryBuilder| {
        let gear = Arc::new(QuotesGear);
        builder.register_core_with_meta("quotes", &[], gear.clone());
        builder.register_system_with_meta("quotes", gear);
    };
    let (router, _) = publish(true, |builder| {
        system(builder);
        manual(builder, "manual", "/manual/{name}", "manual");
    })
    .await
    .unwrap();
    assert_eq!(get(&router, "/quotes/v1/acme").await.0, StatusCode::OK);
    assert_eq!(get(&router, "/manual/acme").await.0, StatusCode::OK);

    let error = publish(true, |builder| {
        system(builder);
        manual(builder, "manual", "/quotes/v1/{name}", "manual");
    })
    .await
    .unwrap_err();
    assert!(error.contains("duplicate REST route"), "{error}");
}

#[tokio::test]
async fn an_unwired_contract_stops_startup() {
    let error = publish(false, |builder| {
        builder.register_core_with_meta("unwired", &[], Arc::new(UnwiredGear));
    })
    .await
    .unwrap_err();
    assert!(
        error.contains("has not wired it") && error.contains("self.wire_quotes_api(ctx).await?"),
        "{error}"
    );
}

#[cfg(feature = "bootstrap")]
mod oop {
    use toolkit::directory::{
        DirectoryClient, RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo,
    };
    use toolkit::runtime::OopServeOptions;

    use super::*;

    /// Refuses every call: serving does not depend on the directory.
    struct NoDirectory;

    #[async_trait]
    impl DirectoryClient for NoDirectory {
        async fn resolve_grpc_service(&self, _name: &str) -> anyhow::Result<ServiceEndpoint> {
            anyhow::bail!("no directory")
        }
        async fn resolve_rest_service(&self, _name: &str) -> anyhow::Result<ServiceEndpoint> {
            anyhow::bail!("no directory")
        }
        async fn list_instances(&self, _gear: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            anyhow::bail!("no directory")
        }
        async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
            anyhow::bail!("no directory")
        }
        async fn register_with_lease(
            &self,
            _info: RegisterInstanceInfo,
        ) -> anyhow::Result<toolkit::directory::RegisterAck> {
            anyhow::bail!("no directory")
        }
        async fn deregister_instance(
            &self,
            _gear: &str,
            _instance: &str,
            _lease: toolkit::directory::RegistrationLease,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn heartbeat(
            &self,
            _gear: &str,
            _instance: &str,
            _lease: toolkit::directory::RegistrationLease,
            _reported: Option<toolkit::directory::ReportedState>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn options() -> (OopServeOptions, std::net::SocketAddr) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut options = OopServeOptions::new(
            "quotes".to_owned(),
            "i-1".to_owned(),
            format!("http://{addr}"),
            addr,
            Arc::new(NoDirectory),
        );
        options.listener = Some(listener);
        options.auth_disabled = true;
        (options, addr)
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str) -> Option<String> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await.ok()?;
        Some(response)
    }

    #[tokio::test]
    async fn the_out_of_process_host_serves_exposed_contracts() {
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("quotes", &[], Arc::new(QuotesGear));
        let cancel = CancellationToken::new();
        let (options, addr) = options();
        let server = tokio::spawn(runtime(builder, &cancel).run_oop_serving(options));

        let quote = tokio::time::timeout(BOUND, async {
            loop {
                if let Some(response) = http_get(addr, "/quotes/v1/acme").await
                    && response.starts_with("HTTP/1.1 200")
                {
                    return response;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the route is served");
        assert!(quote.ends_with("quote of acme"), "{quote}");
        let draft = http_get(addr, "/drafts/v1/acme").await.unwrap();
        assert!(draft.starts_with("HTTP/1.1 404"), "{draft}");

        cancel.cancel();
        tokio::time::timeout(BOUND, server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn the_out_of_process_host_refuses_collisions() {
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("quotes", &[], Arc::new(QuotesGear));
        manual(&mut builder, "manual", "/quotes/v1/{name}", "manual");
        let cancel = CancellationToken::new();
        let (options, _) = options();
        let error = tokio::time::timeout(BOUND, runtime(builder, &cancel).run_oop_serving(options))
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("duplicate REST route"),
            "{error:#}"
        );
    }
}

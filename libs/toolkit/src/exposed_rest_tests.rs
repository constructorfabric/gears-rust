use toolkit_contract::ir::binding::{HttpMethod, HttpMethodBindingIr, StreamFraming};

use super::*;
use crate::api::{OpenApiRegistryImpl, OperationBuilder};
use crate::client_hub::ClientHub;
use crate::healthcheck::{Healthcheck, HealthcheckResult};

trait Quotes: Send + Sync {
    fn id(&self) -> &'static str;
}

struct Named(&'static str);

impl Quotes for Named {
    fn id(&self) -> &'static str {
        self.0
    }
}

struct QuoteGear;

struct NoConfig;
impl crate::config::ConfigProvider for NoConfig {
    fn get_gear_config(&self, _name: &str) -> Option<&serde_json::Value> {
        None
    }
}

fn ctx() -> GearCtx {
    GearCtx::new(
        "quotes",
        uuid::Uuid::new_v4(),
        Arc::new(NoConfig),
        Arc::new(ClientHub::new()),
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Register `GET path` with operation id `id`.
fn route(router: Router, openapi: &dyn OpenApiRegistry, path: &str, id: &str) -> Router {
    OperationBuilder::get(path)
        .operation_id(id)
        .anonymous()
        .handler(|| async { "ok" })
        .json_response(http::StatusCode::OK, "")
        .register(router, openapi)
}

/// The exposed contract `sdk::Api` of `gear`, or its hand-written capability.
fn owner(gear: &str, exposed: bool) -> Owner {
    let gear = gear.to_owned();
    if exposed {
        Owner::Contract {
            contract: "sdk::Api",
            gear,
        }
    } else {
        Owner::HandWritten { gear }
    }
}

/// Add `GET path` for each owner in turn; the error of the first that fails.
fn add_all(requested: &[(&str, bool, &str, &str)]) -> Result<(), String> {
    let openapi = OpenApiRegistryImpl::new();
    let mut ledger = RouteLedger::default();
    let mut router = Router::new();
    for (gear, exposed, path, id) in requested {
        (router, _) = ledger
            .add(
                owner(gear, *exposed),
                router,
                &openapi,
                |router, openapi| Ok(route(router, openapi, path, id)),
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The router is shared, so axum would panic if the route were added.
#[test]
fn a_duplicate_route_names_both_owners() {
    let e = add_all(&[
        ("a", false, "/v1/quotes", "a.list"),
        ("b", true, "/v1/quotes", "b.list"),
    ])
    .unwrap_err();
    assert_eq!(
        e,
        "duplicate REST route `GET /v1/quotes`: registered by the `RestApiCapability` of gear \
         `a` and by contract `sdk::Api` of gear `b`"
    );
}

#[test]
fn a_refused_operation_is_not_documented() {
    let openapi = OpenApiRegistryImpl::new();
    let mut ledger = RouteLedger::default();
    let mut added = |gear, exposed, id| {
        let owner = owner(gear, exposed);
        ledger
            .add(owner, Router::new(), &openapi, |router, api| {
                Ok(route(router, api, "/v1/quotes", id))
            })
            .is_ok()
    };
    assert!(added("a", true, "a.list"));
    assert!(!added("b", false, "b.list"));
    let spec = openapi.operation_specs.get("GET:/v1/quotes").unwrap();
    assert_eq!(spec.operation_id.as_deref(), Some("a.list"));
}

/// A registrar cannot tell that a route was refused; whatever it answers, the
/// collision is what the host reports.
#[test]
fn the_first_collision_wins_over_the_result_of_the_registrar() {
    let openapi = OpenApiRegistryImpl::new();
    let mut ledger = RouteLedger::default();
    let (router, _) = ledger
        .add(owner("a", true), Router::new(), &openapi, |router, api| {
            let router = route(router, api, "/v1/one", "one");
            Ok(route(router, api, "/v1/two", "two"))
        })
        .unwrap();
    let e = ledger
        .add(owner("b", false), router, &openapi, |router, api| {
            let router = route(router, api, "/v1/one", "b.one");
            drop(route(router, api, "/v1/two", "b.two"));
            anyhow::bail!("no route table")
        })
        .unwrap_err()
        .to_string();
    assert!(e.contains("`GET /v1/one`"), "{e}");
}

#[test]
fn one_contract_cannot_register_an_operation_twice() {
    for (path, id, expected) in [
        ("/v1/one", "other", "duplicate REST route"),
        ("/v1/two", "one", "duplicate REST operation id"),
    ] {
        let e = add_all(&[("a", true, "/v1/one", "one"), ("a", true, path, id)]).unwrap_err();
        assert!(e.contains(expected), "{e}");
    }
}

#[test]
fn paths_differing_only_in_parameter_names_collide() {
    let e = add_all(&[
        ("a", true, "/v1/quotes/{id}/lines", "a.lines"),
        ("b", true, "/v1/quotes/{quote}/items", "b.items"),
        ("c", true, "/v1/quotes/{quote}/lines", "c.lines"),
    ])
    .unwrap_err();
    assert!(e.contains("duplicate REST route"), "{e}");
    assert!(e.contains("gear `a`") && e.contains("gear `c`"), "{e}");
}

#[test]
fn one_path_with_other_methods_is_shared_when_the_names_agree() {
    let post = |path: &'static str| {
        let openapi = OpenApiRegistryImpl::new();
        let mut ledger = RouteLedger::default();
        let (router, _) = ledger
            .add(owner("a", true), Router::new(), &openapi, |router, api| {
                Ok(route(router, api, "/v1/quotes/{id}", "a.get"))
            })
            .unwrap();
        ledger
            .add(owner("b", true), router, &openapi, |router, api| {
                Ok(OperationBuilder::post(path)
                    .operation_id("b.post")
                    .anonymous()
                    .handler(|| async { "ok" })
                    .json_response(http::StatusCode::OK, "")
                    .register(router, api))
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    post("/v1/quotes/{id}").unwrap();
    let e = post("/v1/quotes/{quote}").unwrap_err();
    assert!(e.contains("differ only in parameter names"), "{e}");
}

/// The paths that axum refuses side by side, and only those, are reported with
/// their owners.
#[test]
fn paths_collide_where_the_router_refuses_them() {
    let paths = [
        "/a",
        "/a/",
        "/a/{id}",
        "/a/{name}",
        "/a/{*path}",
        "/a/{*rest}",
        "/a/x",
        "/a/x/{*path}",
        "/a/{id}/x",
        "/a/{name}/y",
        "/a/{name}/{*path}",
        "/a/{id}/{name}",
        "/a/pre-{id}",
        "/a/pre-{name}",
        "/a/pre-{*path}",
        "/a/pre-x",
        "/a/{{id}}",
        "/a/{{name}}",
        "/a/{{{id}/x",
        "/a/{{{name}/x",
        "/{x}",
        "/{*x}",
    ];
    let accepts = |first: &str, second: &str| {
        let handler = || axum::routing::get(|| async { "ok" });
        std::panic::catch_unwind(|| {
            drop(
                Router::<()>::new()
                    .route(first, handler())
                    .route(second, handler()),
            );
        })
        .is_ok()
    };
    for first in paths {
        for second in paths {
            let accepted = accepts(first, second);
            let checked = add_all(&[("a", true, first, "a.id"), ("b", false, second, "b.id")]);
            assert_eq!(
                checked.is_ok(),
                accepted,
                "{first} and {second}: {checked:?}"
            );
            if let Err(e) = checked {
                assert!(e.contains("gear `a`") && e.contains("gear `b`"), "{e}");
            }
        }
    }
}

#[test]
fn a_catch_all_beside_a_parameter_is_explained() {
    let e = add_all(&[
        ("a", true, "/v1/files/{id}", "a.get"),
        ("b", false, "/v1/files/{*path}", "b.get"),
    ])
    .unwrap_err();
    assert_eq!(
        e,
        "conflicting REST paths: `/v1/files/{id}` of contract `sdk::Api` of gear `a` and \
         `/v1/files/{*path}` of the `RestApiCapability` of gear `b` have a parameter and a \
         catch-all in the same place"
    );
}

#[test]
fn an_operation_id_is_unique_once_a_contract_is_exposed() {
    let routes = |exposed| {
        [
            ("a", false, "/v1/a", "list"),
            ("b", exposed, "/v1/b", "list"),
        ]
    };
    let e = add_all(&routes(true)).unwrap_err();
    assert!(e.contains("duplicate REST operation id `list`"), "{e}");
    // Two hand-written gears were always allowed to share one.
    add_all(&routes(false)).unwrap();
}

/// Exposing a contract does not make the gear's older routes fail.
#[test]
fn an_exposing_gear_may_share_ids_among_its_hand_written_routes() {
    add_all(&[
        ("quotes", true, "/v1/quotes", "quotes.list"),
        ("quotes", false, "/v1/a", "health"),
        ("quotes", false, "/v1/b", "health"),
        ("other", false, "/v1/c", "health"),
    ])
    .unwrap();

    let ctx = ctx();
    retain_local::<QuoteGear, dyn Quotes>(&ctx, Arc::new(Named("local")));
    let routes = ExposedRoutes {
        contracts: vec![&COMPLETE],
        custom: Some(Arc::new(SharedId)),
    };
    let registered = routes.register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new());
    assert!(registered.is_ok(), "{registered:?}");
}

/// Two hand-written operations with one id.
struct SharedId;

impl RestApiCapability for SharedId {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let router = route(router, openapi, "/v1/a", "health");
        Ok(route(router, openapi, "/v1/b", "health"))
    }
}

/// Passes operations on through a registry of its own, as Chat Engine does.
struct Wrapped;

struct Tee<'a> {
    host: &'a dyn OpenApiRegistry,
    own: OpenApiRegistryImpl,
}

impl OpenApiRegistry for Tee<'_> {
    fn register_operation(&self, spec: &OperationSpec) {
        self.host.register_operation(spec);
        self.own.register_operation(spec);
    }

    fn ensure_schema_raw(
        &self,
        name: &str,
        schemas: Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) -> String {
        self.host.ensure_schema_raw(name, schemas)
    }

    fn as_any(&self) -> &dyn Any {
        self.host.as_any()
    }
}

impl RestApiCapability for Wrapped {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let tee = Tee {
            host: openapi,
            own: OpenApiRegistryImpl::new(),
        };
        Ok(route(router, &tee, "/v1/quotes", "wrapped"))
    }
}

#[test]
fn a_collision_is_refused_through_a_wrapping_registry() {
    let ctx = ctx();
    retain_local::<QuoteGear, dyn Quotes>(&ctx, Arc::new(Named("local")));
    let routes = ExposedRoutes {
        contracts: vec![&COMPLETE],
        custom: Some(Arc::new(Wrapped)),
    };
    let e = routes
        .register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
        .unwrap_err()
        .to_string();
    assert!(e.contains("duplicate REST route `GET /v1/quotes`"), "{e}");
}

#[test]
fn a_refusal_does_not_leak_into_the_next_operation() {
    assert!(refused_during(|| REFUSED.set(true)));
    assert!(!refused_during(|| {}));
    assert!(!refused_during(|| {
        assert!(refused_during(|| REFUSED.set(true)));
    }));
}

/// Marks every response of the router it is given.
struct Layered;

impl RestApiCapability for Layered {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let router = route(router, openapi, "/v1/layered", "layered");
        Ok(router.layer(axum::middleware::map_response(
            |mut response: axum::response::Response| async move {
                let mark = http::HeaderValue::from_static("yes");
                response.headers_mut().insert("x-layered", mark);
                response
            },
        )))
    }
}

/// A layer covers what was registered before it, bare routes included, exactly
/// as when the capability is called without a ledger.
#[tokio::test]
async fn a_hand_written_layer_covers_the_same_routes_as_without_a_ledger() {
    use tower::ServiceExt as _;

    let openapi = OpenApiRegistryImpl::new();
    let ctx = ctx();
    let earlier = || {
        Router::new()
            .route("/v1/bare", axum::routing::get(|| async { "ok" }))
            .route("/v1/earlier", axum::routing::get(|| async { "ok" }))
    };
    let direct = Layered.register_rest(&ctx, earlier(), &openapi).unwrap();
    let checked = RouteLedger::default()
        .add_hand_written(&Layered, &ctx, earlier(), &openapi)
        .unwrap();

    for router in [direct, checked] {
        let router = route(router, &openapi, "/v1/later", "later");
        let mut layered = Vec::new();
        for path in ["/v1/bare", "/v1/earlier", "/v1/layered", "/v1/later"] {
            let request = http::Request::get(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), 200, "{path}");
            layered.push(response.headers().contains_key("x-layered"));
        }
        assert_eq!(layered, [true, true, true, false]);
    }
}

fn binding() -> HttpBindingIr {
    let method = |name: &str, path: &str, optional| HttpMethodBindingIr {
        method_name: name.to_owned(),
        http_method: HttpMethod::Get,
        path_template: path.to_owned(),
        field_bindings: Vec::new(),
        retryable: false,
        streaming: false,
        stream_framing: StreamFraming::default(),
        optional,
    };
    HttpBindingIr {
        base_path: "/v1".to_owned(),
        methods: vec![
            method("list", "/quotes", false),
            method("get", "/quotes/{id}", false),
            method("preview", "/quotes/{id}/preview", true),
        ],
    }
}

fn register_all(
    ctx: &GearCtx,
    router: Router,
    openapi: &dyn OpenApiRegistry,
) -> anyhow::Result<Router> {
    local::<QuoteGear, dyn Quotes>(ctx, "sdk::Quotes", "wire_quotes")?;
    let router = route(router, openapi, "/v1/quotes", "quotes.list");
    Ok(route(router, openapi, "/v1/quotes/{id}", "quotes.get"))
}

// The signature is the registrar's.
#[allow(clippy::unnecessary_wraps)]
fn register_part(
    _ctx: &GearCtx,
    router: Router,
    openapi: &dyn OpenApiRegistry,
) -> anyhow::Result<Router> {
    Ok(route(router, openapi, "/v1/quotes", "quotes.list"))
}

static COMPLETE: ExposedContract = ExposedContract {
    gear: TypeId::of::<QuoteGear>,
    contract: "sdk::Quotes",
    binding,
    register: register_all,
};

static PARTIAL: ExposedContract = ExposedContract {
    gear: TypeId::of::<QuoteGear>,
    contract: "sdk::Quotes",
    binding,
    register: register_part,
};

/// Hand-written routes beside the exposed contract.
struct Custom {
    path: &'static str,
}

impl RestApiCapability for Custom {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        Ok(route(router, openapi, self.path, "custom"))
    }

    fn healthcheck(&self, _ctx: &GearCtx) -> Option<Arc<dyn Healthcheck>> {
        struct Ready;
        #[async_trait::async_trait]
        impl Healthcheck for Ready {
            fn name(&self) -> &'static str {
                "ready"
            }
            async fn check(&self) -> HealthcheckResult {
                HealthcheckResult::healthy()
            }
        }
        Some(Arc::new(Ready))
    }

    fn advertised_in_directory(&self) -> bool {
        false
    }
}

fn register(
    exposed: &'static ExposedContract,
    custom: Option<&'static str>,
    wired: bool,
) -> String {
    let ctx = ctx();
    if wired {
        retain_local::<QuoteGear, dyn Quotes>(&ctx, Arc::new(Named("local")));
    }
    let routes = ExposedRoutes {
        contracts: vec![exposed],
        custom: custom.map(|path| Arc::new(Custom { path }) as Arc<dyn RestApiCapability>),
    };
    match routes.register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new()) {
        Ok(_) => "ok".to_owned(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn an_unwired_contract_says_which_call_is_missing() {
    let e = register(&COMPLETE, None, false);
    assert!(
        e.contains("gear `quotes` exposes `sdk::Quotes`") && e.contains("self.wire_quotes(ctx)"),
        "{e}"
    );
    assert_eq!(register(&COMPLETE, None, true), "ok");
}

#[test]
fn a_registrar_must_add_every_required_operation() {
    let e = register(&PARTIAL, None, true);
    assert_eq!(
        e,
        "the REST registrar of `sdk::Quotes` left operations unregistered: get (GET /v1/quotes/{id})"
    );
}

#[test]
fn hand_written_routes_of_the_gear_are_kept_and_checked() {
    assert_eq!(register(&COMPLETE, Some("/v1/health"), true), "ok");
    let e = register(&COMPLETE, Some("/v1/quotes"), true);
    assert!(
        e.contains("contract `sdk::Quotes`") && e.contains("`RestApiCapability` of gear `quotes`"),
        "{e}"
    );
}

#[test]
fn the_custom_capability_keeps_its_healthcheck_and_advertisement() {
    let routes = |custom| ExposedRoutes {
        contracts: vec![&COMPLETE],
        custom,
    };
    let ctx = ctx();
    let with = routes(Some(Arc::new(Custom { path: "/x" })));
    assert!(with.healthcheck(&ctx).is_some());
    assert!(!with.advertised_in_directory());

    let without = routes(None);
    assert!(without.healthcheck(&ctx).is_none());
    assert!(without.advertised_in_directory());
}

/// Consumers in the process may get a remote client; inbound requests are
/// still answered by the gear itself.
#[test]
fn a_registered_client_does_not_replace_the_local_implementation() {
    let ctx = ctx();
    retain_local::<QuoteGear, dyn Quotes>(&ctx, Arc::new(Named("local")));
    ctx.client_hub()
        .register::<dyn Quotes>(Arc::new(Named("remote")));
    let served = local::<QuoteGear, dyn Quotes>(&ctx, "sdk::Quotes", "wire_quotes").unwrap();
    assert_eq!(served.id(), "local");
}

#[test]
fn a_gear_without_exposed_contracts_keeps_its_own_capability() {
    assert!(ExposedRoutes::of_gear(TypeId::of::<QuoteGear>(), None).is_none());
}

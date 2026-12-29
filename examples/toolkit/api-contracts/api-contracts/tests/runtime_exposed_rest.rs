//! The real `ApiContracts` gear booted by `HostRuntime`: v1 from its
//! hand-written `RestApiCapability`, v2 from `expose = [rest]`, one listener.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use api_contracts_sdk::models::{
    ChargeRequest, ChargeV2Request, ListPaymentsFilter, PaymentStatus,
};
use api_contracts_sdk::{PaymentApi, PaymentApiRestClient, PaymentApiV2, PaymentApiV2RestClient};
use async_trait::async_trait;
use axum::Router;
use cf_api_contracts::ApiContracts;
use futures_util::StreamExt as _;
use parking_lot::Mutex;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::api::{OpenApiInfo, OpenApiRegistry, OpenApiRegistryImpl};
use toolkit::config::ConfigProvider;
use toolkit::contracts::{ApiGatewayCapability, Gear};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::HostRuntime;
use toolkit::{ClientHub, DbOptions, GearCtx, RestHealthcheckRegistry};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::SecurityContext;

const BOUND: Duration = Duration::from_secs(15);

/// Keeps the finished router; the test serves it itself.
#[derive(Default)]
struct Gateway {
    openapi: OpenApiRegistryImpl,
    router: Mutex<Option<Router>>,
    done: tokio::sync::Notify,
}

#[async_trait]
impl Gear for Gateway {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

impl ApiGatewayCapability for Gateway {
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

/// `gears.api-contracts`, or nothing.
struct Config(Option<serde_json::Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, name: &str) -> Option<&serde_json::Value> {
        self.0.as_ref().filter(|_| name == "api-contracts")
    }
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

struct Booted {
    base_url: String,
    hub: Arc<ClientHub>,
    document: serde_json::Value,
}

/// Runs the gear through startup and serves what it published.
async fn boot(config: Option<serde_json::Value>) -> Booted {
    let gear = Arc::new(ApiContracts);
    let gateway = Arc::new(Gateway::default());
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta("api-contracts", &[], gear.clone());
    builder.register_rest_with_meta("api-contracts", gear);
    builder.register_core_with_meta("gateway", &[], gateway.clone());
    builder.register_rest_host_with_meta("gateway", gateway.clone());

    let hub = Arc::new(ClientHub::new());
    // The linked `api-contracts-grpc` gear consumes `AuthNResolverApi`.
    #[cfg(feature = "grpc-server")]
    hub.register::<dyn authn_resolver_sdk::AuthNResolverApi>(Arc::new(
        authn_resolver_sdk::testing::MockAuthNResolver::new(),
    ));

    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().unwrap(),
        Arc::new(Config(config)),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    );
    let mut running = tokio::spawn(runtime.run_gear_phases());
    tokio::select! {
        () = gateway.done.notified() => {}
        ended = &mut running => panic!("ended before publication: {ended:?}"),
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
    // A gateway sets the caller's context after authenticating.
    let router = gateway
        .router
        .lock()
        .take()
        .unwrap()
        .layer(axum::Extension(SecurityContext::anonymous()));
    Booted {
        base_url: serve(router).await,
        hub,
        document: serde_json::to_value(&document).unwrap(),
    }
}

fn ctx() -> SecurityContext {
    SecurityContext::anonymous()
}

#[tokio::test]
async fn the_gear_serves_both_versions_and_its_manual_streams() {
    let booted = boot(None).await;
    let v1 = PaymentApiRestClient::new(ClientConfig::new(booted.base_url.clone())).unwrap();
    let v2 = PaymentApiV2RestClient::new(ClientConfig::new(booted.base_url.clone())).unwrap();

    let first = PaymentApi::charge(&v1, ctx(), ChargeRequest::new(1_000, "CHF", "v1"))
        .await
        .unwrap();
    let second = PaymentApiV2::charge(&v2, ctx(), ChargeV2Request::new(2_000, "CHF", "boot-1"))
        .await
        .unwrap();

    // One store behind both versions.
    let invoice = PaymentApiV2::get_invoice(&v2, ctx(), first.payment_id.to_string())
        .await
        .unwrap();
    assert_eq!(invoice.payment_id, first.payment_id);

    let francs = || ListPaymentsFilter::new(None, Some("CHF".to_owned()));
    let sse: Vec<_> = PaymentApi::list_payments(&v1, ctx(), francs())
        .map(|item| item.unwrap().payment_id)
        .collect()
        .await;
    let multipart: Vec<_> = PaymentApi::stream_payments(&v1, ctx(), francs())
        .await
        .expect("the feed opens")
        .map(|item| item.unwrap().payment_id)
        .collect()
        .await;
    for listed in [&sse, &multipart] {
        assert!(
            listed.contains(&first.payment_id) && listed.contains(&second.payment_id),
            "{listed:?}"
        );
    }

    let refused = PaymentApi::stream_payments(
        &v1,
        ctx(),
        ListPaymentsFilter::new(Some(PaymentStatus::Failed), None),
    )
    .await
    .map(|_| ())
    .expect_err("the open itself fails");
    assert!(
        matches!(refused, CanonicalError::FailedPrecondition { .. }),
        "{refused:?}"
    );

    let paths = booted.document["paths"].as_object().unwrap();
    let mut documented: Vec<_> = paths.keys().map(String::as_str).collect();
    documented.sort_unstable();
    assert_eq!(
        documented,
        [
            "/api-contracts/v1/invoices/{invoice_id}",
            "/api-contracts/v1/payments",
            "/api-contracts/v1/payments/charge",
            "/api-contracts/v1/payments/feed",
            "/api-contracts/v2/invoices/{invoice_id}",
            "/api-contracts/v2/payments/charge",
        ]
    );
}

/// Configuration can send this process's own consumers elsewhere. The routes it
/// publishes still answer from the local implementation, so a request can never
/// be forwarded to a provider that forwards it back.
#[tokio::test]
async fn exposed_routes_ignore_a_remote_client_override() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let elsewhere = serve(Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async { axum::http::StatusCode::NOT_FOUND }
    }))
    .await;
    let booted = boot(Some(json!({
        "clients": {"provides": {"payment_api_v2": {"transport": "rest", "endpoint": elsewhere}}}
    })))
    .await;

    let over_http = PaymentApiV2RestClient::new(ClientConfig::new(booted.base_url)).unwrap();
    PaymentApiV2::charge(
        &over_http,
        ctx(),
        ChargeV2Request::new(700, "USD", "boot-2"),
    )
    .await
    .expect("served locally");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    booted
        .hub
        .get::<dyn PaymentApiV2>()
        .unwrap()
        .charge(ctx(), ChargeV2Request::new(700, "USD", "boot-3"))
        .await
        .expect_err("the other host has no such route");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

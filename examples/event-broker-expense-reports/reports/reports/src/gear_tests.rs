//! Exercise the real reports consumer registration between `init` and `post_init`.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthenticationOutcome, AuthenticationRequest, AuthenticationResult, CachePolicy,
    WireSecurityContext,
};
use axum::{Json, Router, http::HeaderMap, routing::post};
use event_broker_expense_reports_test_idp::{Persona, TestIdp};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::contract_support::{runtime::config::InternalTokenProvider, wiring::ClientTuning};
use toolkit::discovery::{ConsumerRegistration, EndpointResolver, ResolveError, WireOutcome};
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_security::{BearerAuthenticator, DynBearerAuthenticator};
use uuid::Uuid;

use super::{ReplicaId, ReportsGear, Role, resolve_replica_id};

const WORKLOAD: &str = "reports-test-workload";

struct Settings(Value);

impl ConfigProvider for Settings {
    fn get_gear_config(&self, name: &str) -> Option<&Value> {
        (name == "reports").then_some(&self.0)
    }
}

struct Directory(String);

#[async_trait]
impl EndpointResolver for Directory {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        Ok((gear == "authn-resolver").then(|| self.0.clone()))
    }
}

fn authenticated(persona: Persona) -> Json<AuthenticationOutcome> {
    let identity = WireSecurityContext::new(persona.subject_id(), persona.tenant_id(), vec![])
        .with_subject_type(persona.subject_type());
    Json(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity, CachePolicy::NoStore),
    ))
}

fn wire_authn(hub: &ClientHub, directory: Directory) -> anyhow::Result<()> {
    let registration = toolkit::inventory::iter::<ConsumerRegistration>
        .into_iter()
        .find(|r| r.owner_gear == "reports" && r.dep_gear == "authn-resolver")
        .ok_or_else(|| anyhow::anyhow!("missing reports AuthN consumer"))?;
    let tuning = ClientTuning {
        require_tls: Some(false),
        internal_token_provider: Some(InternalTokenProvider::from_token(WORKLOAD.into())),
        ..ClientTuning::default()
    };
    let outcome = (registration.wire)(hub, Arc::new(directory), tuning)?;
    assert!(matches!(outcome, WireOutcome::Remote));
    Ok(())
}

// Only the verdict crosses back to the test. Never include a credential in a failure.
fn check_request(
    role: Role,
    headers: &HeaderMap,
    request: &AuthenticationRequest,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        headers
            .get("x-toolkit-internal-token")
            .is_some_and(|v| v == WORKLOAD),
        "missing or incorrect workload credential"
    );
    anyhow::ensure!(
        !headers.contains_key("authorization"),
        "user bearer leaked into Authorization"
    );
    let bearer = request.bearer_token.expose_secret();
    match role {
        Role::Api => anyhow::ensure!(bearer == "user-token", "expected the inbound bearer"),
        Role::Worker => anyhow::ensure!(bearer.starts_with("eyJ"), "expected the worker JWT"),
    }
    Ok(())
}

async fn run_role(role: Role) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let idp = TestIdp::spawn("expense-reports").await;
    let worker = Persona::WorkerA;
    let settings = Settings(json!({"config": {
        "role": if role == Role::Api { "api" } else { "worker" },
        "broker_url": "http://broker.example.test:8080",
        "sign_in": {"url": "https://localhost:8443", "realm": "expense-reports", "client_id": "web"},
        "worker_tenants": [{
            "tenant_id": worker.tenant_id(), "client_id": worker.client_id(),
            "client_secret": worker.client_secret(),
        }],
        "worker_token_issuer": {
            "url": idp.issuer(), "ca_certificate_paths": [idp.write_ca_bundle(dir.path())]
        },
        "page_dir": "/app/ui",
    }}));
    let process = Arc::new(ClientHub::new());
    let db = toolkit_db::connect_db("sqlite::memory:", toolkit_db::ConnectOpts::default()).await?;
    let ctx = GearCtx::new(
        "reports",
        Uuid::new_v4(),
        Arc::new(settings),
        process.clone(),
        CancellationToken::new(),
    )
    .with_db(toolkit_db::legacy::DBProvider::new(db));
    let gear = ReportsGear {
        replica_id_override: Some(ReplicaId::try_new("worker-test".into())?),
        ..Default::default()
    };
    gear.init(&ctx).await?;
    assert!(gear.sign_in.get().is_none());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let directory = Directory(format!("http://{}", listener.local_addr()?));
    let (observed, mut calls) = tokio::sync::mpsc::channel(1);
    let router = Router::new().route(
        "/authn-resolver/v1/authenticate",
        post(
            move |headers: HeaderMap, Json(request): Json<AuthenticationRequest>| {
                drop(observed.try_send(check_request(role, &headers, &request)));
                let response = authenticated(match role {
                    Role::Api => Persona::Alice,
                    Role::Worker => Persona::WorkerA,
                });
                async move { response }
            },
        ),
    );
    let peer = tokio::spawn(async move { axum::serve(listener, router).await });
    wire_authn(&ctx.client_hub(), directory)?;
    gear.post_init(&ctx).await?;

    match role {
        Role::Api => {
            let bearer = process.get::<DynBearerAuthenticator>()?;
            let context = bearer.authenticate("user-token").await?;
            assert_eq!(context.subject_id(), Persona::Alice.subject_id());
        }
        Role::Worker => {
            let sign_in = gear
                .sign_in
                .get()
                .ok_or_else(ReportsGear::not_initialized)?;
            let config = gear.config.get().ok_or_else(ReportsGear::not_initialized)?;
            let identity = sign_in.sign_in(&config.worker_tenants()[0]).await?;
            identity.shutdown().await;
            assert_eq!(identity.context.subject_id(), worker.subject_id());
        }
    }
    peer.abort();
    calls.try_recv()?
}

#[tokio::test]
async fn api_installs_the_remote_authenticator_for_the_process() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), run_role(Role::Api)).await?
}

#[tokio::test]
async fn worker_checks_its_first_token_with_the_remote_resolver() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), run_role(Role::Worker)).await?
}

#[test]
fn an_overlong_host_name_is_rejected_without_being_quoted() {
    let host_name = "h".repeat(67);
    let error = resolve_replica_id(Err(std::env::VarError::NotPresent), || {
        Ok(host_name.clone().into())
    })
    .expect_err("a 67-byte host name is not a replica id");
    let message = error.to_string();
    assert!(message.starts_with("the host name"), "{message}");
    assert!(!message.contains(&host_name), "{message}");
}

#[test]
fn the_environment_value_wins_over_the_host_name() -> anyhow::Result<()> {
    let id = resolve_replica_id(Ok("pod-0".into()), || panic!("the host name is not read"))?;
    assert_eq!(id, ReplicaId::try_new("pod-0".into())?);
    Ok(())
}

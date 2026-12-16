//! Readiness checks shared by every topology.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Instant;

use anyhow::{Result, bail, ensure};
use cf_system_sdks::directory::{
    DirectoryServiceClient, ResolveGrpcServiceRequest, ResolveGrpcServiceResponse,
};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use tokio::time::sleep;

use crate::poll::{CALL, RECHECK, STARTUP};
use crate::process::Process;

/// An HTTP client for talking to topology processes: no proxy, no redirects,
/// bounded calls.
pub fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CALL)
        .build()?)
}

async fn get(client: &Client, url: String) -> Result<(StatusCode, String)> {
    let response = client.get(url).send().await?;
    Ok((response.status(), response.text().await?))
}

/// `None` when the `OoP` listener at `base` reports ready (`GET <base>/readyz`
/// answers `200` with `"ready": true`); otherwise its status and body, or why
/// there was no answer.
pub(crate) async fn unready(client: &Client, base: &str) -> Option<String> {
    match get(client, format!("{base}/readyz")).await {
        Ok((status, body)) => {
            let ready = status.is_success()
                && serde_json::from_str::<Value>(&body).is_ok_and(|report| report["ready"] == true);
            (!ready).then(|| format!("{status} {body}"))
        }
        Err(error) => Some(format!("{error:#}")),
    }
}

/// The `/health` answer of the listener at `base`, for a failure message.
pub(crate) async fn health(client: &Client, base: &str) -> String {
    match get(client, format!("{base}/health")).await {
        Ok((status, body)) => format!("{status} {body}"),
        Err(error) => format!("{error:#}"),
    }
}

/// Waits until `process` is live and its `OoP` listener at `base` reports
/// ready ([`unready`]), bounded by [`STARTUP`]. Fails at once if the process
/// exits.
pub(crate) async fn until_ready(process: &mut Process, base: &str) -> Result<()> {
    let client = http_client()?;
    let until = Instant::now() + STARTUP;
    loop {
        process.require_live()?;
        let Some(last) = unready(&client, base).await else {
            return process.require_owned();
        };
        if Instant::now() >= until {
            bail!(
                "{base}/readyz not ready within {STARTUP:?}; last answer: {last}; /health: {}",
                health(&client, base).await
            );
        }
        sleep(RECHECK).await;
    }
}

/// What a flight-control host must have published before it counts as ready.
#[derive(Debug, Clone)]
pub struct AdmissionChecks<'a> {
    /// Name used in failure messages (for example `"Core"`).
    pub label: &'a str,
    /// Types-registry entity ids that must be `active`.
    pub registry_entities: &'a [&'a str],
    /// gRPC service names the directory must resolve to the hub endpoint.
    pub grpc_services: &'a [&'a str],
}

/// The endpoints a flight-control host published.
#[derive(Debug, Clone)]
pub struct Admission {
    /// `http://127.0.0.1:<port>` of the gRPC hub (also the directory).
    pub grpc: String,
    /// The REST host (API gateway) base URL.
    pub gateway: Url,
}

/// Asks the directory at `endpoint` to resolve `service_name` and asserts that
/// it points back at `endpoint`.
async fn resolve_grpc_service(endpoint: &str, token: &str, service_name: &str) -> Result<()> {
    let transport = tonic::transport::Endpoint::from_shared(endpoint.to_owned())?
        .connect_timeout(CALL)
        .timeout(CALL)
        .connect()
        .await?;
    let mut directory = DirectoryServiceClient::new(transport);
    let mut request = tonic::Request::new(ResolveGrpcServiceRequest {
        service_name: service_name.to_owned(),
    });
    request
        .metadata_mut()
        .insert("x-toolkit-internal-token", token.parse()?);
    let response = directory.resolve_grpc_service(request).await?;
    assert_eq!(
        response.into_inner(),
        ResolveGrpcServiceResponse {
            endpoint_uri: endpoint.to_owned()
        }
    );
    Ok(())
}

/// Waits until the flight-control host `core` has installed its late gRPC
/// services, published its REST endpoint, and satisfied `checks`.
///
/// `token` is the platform-plane internal token. Fails with the child's exit
/// status if it dies, and after [`STARTUP`] otherwise.
pub async fn flight_control_admitted(
    core: &mut Process,
    client: &Client,
    token: &str,
    checks: &AdmissionChecks<'_>,
) -> Result<Admission> {
    let until = Instant::now() + STARTUP;
    loop {
        if let Some(status) = core.try_exit()? {
            anyhow::bail!("{} exited before admission ({status})", checks.label);
        }
        core.verify_identity()?;
        let events = core.log_events()?;
        let field = |message: &str, name: &str| {
            events
                .iter()
                .find(|event| event["fields"]["message"] == message)
                .and_then(|event| event["fields"][name].as_str())
        };
        if events.iter().any(|e| {
            e["fields"]["message"] == "late gRPC services installed on the running listener"
        }) && let Some(grpc) = field("gRPC hub listening", "bound_addr")
            && let Some(http) = field(
                "REST host endpoint published for directory registration",
                "endpoint",
            )
        {
            let addr: SocketAddr = grpc.parse()?;
            let base = Url::parse(http)?;
            ensure!(
                addr.ip() == Ipv4Addr::LOCALHOST
                    && base.scheme() == "http"
                    && base.host_str() == Some("127.0.0.1"),
                "unexpected fixture listener"
            );
            if entities_active(core, client, token, &base, checks.registry_entities).await? {
                let endpoint = format!("http://{addr}");
                for service in checks.grpc_services {
                    core.verify_identity()?;
                    resolve_grpc_service(&endpoint, token, service).await?;
                }
                core.verify_identity()?;
                return Ok(Admission {
                    grpc: endpoint,
                    gateway: base,
                });
            }
        }
        ensure!(
            Instant::now() < until,
            "{} did not admit its fixture plugins",
            checks.label
        );
        sleep(RECHECK).await;
    }
}

async fn entities_active(
    core: &Process,
    client: &Client,
    token: &str,
    base: &Url,
    ids: &[&str],
) -> Result<bool> {
    for id in ids {
        core.verify_identity()?;
        let url = base.join(&format!(
            "/types-registry/v2/platform/entities/{id}?$select=content"
        ))?;
        let response = client
            .get(url)
            .header("x-toolkit-internal-token", token)
            .send()
            .await?;
        if !response.status().is_success() {
            return Ok(false);
        }
        let body: Value = response.json().await?;
        if !(body["gts_id"] == *id && body["lifecycle_status"] == "active") {
            return Ok(false);
        }
    }
    Ok(true)
}

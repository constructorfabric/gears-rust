//! Event Broker layer over the shared multi-process harness (`oop-harness`).
//!
//! The harness owns process spawning, supervision, binary selection, ports,
//! readiness polling and log capture. This file keeps only what is specific to
//! the broker: the Core (flight-control) config, the broker config, the owner
//! and unknown bearer fixtures, registry documents and the EB-specific
//! assertions.

use std::fs;
#[cfg(feature = "e2e-flight-control")]
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
#[cfg(feature = "e2e-flight-control")]
use std::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use oop_harness::binary;
#[cfg(feature = "e2e-flight-control")]
use oop_harness::failure;
use oop_harness::poll::{RECHECK, STARTUP};
use oop_harness::process::clean_command;
use oop_harness::readiness::{self, AdmissionChecks};
use oop_harness::{Home, ProcessOptions, ports};
use reqwest::{Client, Url};
#[cfg(feature = "e2e-flight-control")]
use reqwest::{Method, StatusCode, header};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

pub use oop_harness::Process;

pub const OWNER: &str = "local-cutover-owner-fixture";
pub const OWNER_SUBJECT: uuid::Uuid = uuid::uuid!("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
pub const OWNER_TENANT: uuid::Uuid = uuid::uuid!("00000000-0000-0000-0000-000000000002");
pub const UNKNOWN: &str = "local-cutover-unknown-fixture";
const TOPIC: &str = "gts.cf.core.events.topic.v1~";
#[cfg(feature = "e2e-flight-control")]
const EVENT: &str = "gts.cf.core.events.event.v1~";
#[cfg(feature = "e2e-flight-control")]
const REGISTRY_ENTITIES: &str = "/types-registry/v2/platform/entities";
const POLICY: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~cf.e2e.eb_test_policy.plugin.v1";
const AUTH_PLUGIN: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.static_authn_resolver.plugin.v1";
const AUTH_SERVICE: &str = "test_flight_control.v1.BearerValidation";

/// Spawns a broker-fixture process whose log must never carry a test credential.
fn start_process(command: Command, home: &Path, name: &str, workload: &str) -> Result<Process> {
    Process::spawn(
        command,
        home,
        name,
        ProcessOptions::default()
            .role("broker")
            .secrets([OWNER, UNKNOWN, workload]),
    )
}

/// The credential-checked log for an error report. A log that carries a
/// credential is replaced by a one-line notice, so the report never hides the
/// error it describes and never prints the credential.
pub fn report_log(process: &Process) -> String {
    process
        .safe_log()
        .unwrap_or_else(|error| format!("log withheld: {error}"))
}

/// Waits for Core to publish its endpoints and admit the broker fixture plugins.
async fn admitted(core: &mut Process, client: &Client, workload: &str) -> Result<(String, Url)> {
    let admission = readiness::flight_control_admitted(
        core,
        client,
        workload,
        &AdmissionChecks {
            label: "Core",
            registry_entities: &[POLICY, AUTH_PLUGIN],
            grpc_services: &[AUTH_SERVICE],
        },
    )
    .await?;
    Ok((admission.grpc, admission.gateway))
}

#[derive(Debug)]
struct Binaries {
    broker: PathBuf,
    core: PathBuf,
}

#[cfg(feature = "e2e-flight-control")]
#[allow(
    dead_code,
    reason = "explicit selection is used by standalone and rebalance targets"
)]
impl Binaries {
    fn selected() -> Result<Self> {
        let broker = binary::validated_env_path("E2E_BINARY")?;
        let core = binary::validated_env_path("E2E_FLIGHT_CONTROL_BINARY")?;
        ensure!(
            broker != core,
            "broker and flight control must use distinct executables"
        );
        Ok(Self { broker, core })
    }
}

pub struct Pair {
    core: Process,
    home: Home,
    pub workload: String,
    pub grpc: String,
    #[cfg(feature = "e2e-flight-control")]
    pub gateway: Url,
    pub base: String,
    pub client: Client,
    config: PathBuf,
    broker_binary: PathBuf,
}

fn core_config(home: &Path, auth: &Value) -> Value {
    let subject = OWNER_SUBJECT;
    let t0 = "00000000-0000-0000-0000-000000000001";
    let ta = OWNER_TENANT;
    let tb = "00000000-0000-0000-0000-000000000003";
    let tc = "00000000-0000-0000-0000-000000000004";
    let tx = "00000000-0000-0000-0000-000000000005";
    json!({
        "server":{"home_dir":home},
        "logging":{"default":{"console_level":"debug","console_format":"json"}},
        "database":{"servers":{"sqlite":{"engine":"sqlite"}}},
        "gears":{
            "grpc-hub":{"config":{"listen_addr":"127.0.0.1:0","internal_auth":auth,"internal_auth_enforcement":"required"}},
            "api-gateway":{"config":{"bind_addr":"127.0.0.1:0","internal_auth":auth,"auth_disabled":false,"require_auth_by_default":true}},
            "service-discovery":{"config":{"trusted_registrars":["e2e-platform"]}},
            "types-registry":{"database":{"server":"sqlite","file":"registry.db"},"config":{}},
            "authn-resolver":{"config":{"vendor":"constructorfabric"}},
            "static-authn-plugin":{"config":{"vendor":"constructorfabric","mode":"static_tokens","tokens":[
                {"token":OWNER,"identity":{"subject_id":subject,"subject_tenant_id":ta,"subject_type":"user","token_scopes":[]}}
            ]}},
            "tenant-resolver":{"config":{"vendor":"fixture-tenants"}},
            "static-tr-plugin":{"config":{"vendor":"fixture-tenants","tenants":[{"id":t0,"name":"T0"},
                {"id":ta,"name":"TA","parent_id":t0},{"id":tb,"name":"TB","parent_id":t0},
                {"id":tc,"name":"TC","parent_id":ta},{"id":tx,"name":"TX","parent_id":ta,"self_managed":true}]}},
            "authz-resolver":{"config":{"vendor":"fixture-shipped"}},
            "tr-authz-plugin":{"config":{"vendor":"fixture-shipped","priority":1}},
            "eb-test-policy":{"config":{}},
            "test-flight-control-authn":{"config":{}}
        }
    })
}

impl Pair {
    pub async fn start() -> Result<Self> {
        let addr = ports::free_loopback_addr()?;
        Self::start_with_addr(addr).await
    }

    #[cfg(feature = "e2e-flight-control")]
    pub async fn start_at(addr: SocketAddr) -> Result<Self> {
        Self::start_with_addr(addr).await
    }

    async fn start_with_addr(addr: SocketAddr) -> Result<Self> {
        let binaries = Binaries {
            broker: std::env::var_os("E2E_BINARY").map_or_else(
                || PathBuf::from(env!("CARGO_BIN_EXE_cf-gears-event-broker-server")),
                PathBuf::from,
            ),
            core: binary::env_path("E2E_FLIGHT_CONTROL_BINARY", "the split-process test")?,
        };
        Self::launch(addr, binaries, &[]).await
    }

    #[cfg(feature = "e2e-flight-control")]
    #[allow(
        dead_code,
        reason = "standalone and rebalance require explicit executable selection"
    )]
    pub(super) async fn start_selected(documents: &[Value]) -> Result<Self> {
        let binaries = Binaries::selected()?;
        let addr = ports::ephemeral();
        Self::launch(addr, binaries, documents).await
    }

    async fn launch(addr: SocketAddr, binaries: Binaries, documents: &[Value]) -> Result<Self> {
        let home = Home::new()?;
        let core_home = home.create_dir("flight-control")?;
        let eb_home = home.create_dir("event-broker")?;
        let workload = uuid::Uuid::new_v4().to_string();
        let auth = json!({"provider":"shared_secret","secret":workload,"peer_name":"e2e-platform"});
        let config = core_home.join("config.yaml");
        let mut settings = core_config(&core_home, &auth);
        if !documents.is_empty() {
            settings["gears"]["types-registry"]["config"]["registration_policy"] = json!({
                "gts.cf.core.events.event.v1~x.eb.*": {"allowed_vendors":["x"]},
                "gts.cf.core.events.topic.v1~x.eb.*": {"allowed_vendors":["x"]},
            });
        }
        fs::write(&config, settings.to_string())?;
        let mut cmd = clean_command(&binaries.core);
        cmd.arg("--config").arg(config).arg("run");
        let started = Instant::now();
        let mut core = start_process(cmd, &core_home, "flight-control", &workload)?;
        let client = readiness::http_client()?;
        let admission = timeout(STARTUP, admitted(&mut core, &client, &workload)).await;
        let (grpc, gateway) = match admission {
            Ok(Ok(endpoints)) => {
                println!(
                    "Core {} admitted in {} ms",
                    core.pid(),
                    started.elapsed().as_millis()
                );
                endpoints
            }
            Ok(Err(error)) => {
                let output = report_log(&core);
                return Err(error.context(format!("Core failed before admission:\n{output}")));
            }
            Err(_) => {
                let output = report_log(&core);
                anyhow::bail!("Core admission timed out after {STARTUP:?}:\n{output}");
            }
        };
        let base = format!("http://{addr}");
        let config = eb_home.join("config.yaml");
        let eb = json!({"server":{"home_dir":eb_home},
        "logging":{"default":{"console_level":"info","console_format":"json"}},
        "database":{"servers":{"sqlite":{"engine":"sqlite"}}},
        "oop_http":{"listen_addr":addr.to_string(),"advertise_uri":base,"allow_loopback_advertise":true,"auth_disabled":false,"internal_auth":auth},
        "gears":{"event-broker":{"database":{"server":"sqlite","file":"event_broker.db"},
            "clients":{"consumes":{"types-registry":{"endpoint":gateway.as_str()},"authz-resolver":{"endpoint":gateway.as_str()}}},
            "config":{"mode":"standalone","process":{"cluster":{"mode":"memory"}},
                "backends":{"main":{"type":"gts.cf.core.events.backend.v1~cf.core.backend.memory.v1~"}},
                "backend_routing":{(TOPIC):"main"},"topics":{(TOPIC):{}}}
        }}});
        fs::write(&config, eb.to_string())?;
        Ok(Self {
            core,
            home,
            workload,
            grpc,
            #[cfg(feature = "e2e-flight-control")]
            gateway,
            base,
            client,
            config,
            broker_binary: binaries.broker,
        })
    }

    #[cfg(feature = "e2e-flight-control")]
    #[allow(
        dead_code,
        reason = "standalone and rebalance retain the same Core through broker restarts"
    )]
    pub(super) fn core_pid(&self) -> Result<u32> {
        self.core.verify_identity()?;
        Ok(self.core.pid())
    }

    #[cfg(feature = "e2e-flight-control")]
    pub(super) async fn registry_documents(
        &self,
        documents: &[Value],
    ) -> Result<Vec<header::HeaderValue>> {
        let mut etags = Vec::new();
        for document in documents {
            let (id, kind) = Self::document_identity(document)?;
            let path = format!("{REGISTRY_ENTITIES}/{id}?$select=content");
            let response = self.registry_request(Method::GET, &path)?.send().await?;
            let status = response.status();
            let mime = response.headers().get(header::CONTENT_TYPE).cloned();
            let etag = response.headers().get(header::ETAG).cloned();
            let actual = self.registry_json(response).await?;
            assert_eq!(
                (status, mime.as_ref().and_then(|v| v.to_str().ok()), &actual),
                (
                    StatusCode::OK,
                    Some("application/json"),
                    &Self::registry_row(id, kind, document)
                ),
            );
            let etag = etag.context("admitted fixture must have an ETag")?;
            println!(
                "Core {} read {id} at ETag {}: {actual}",
                self.core_pid()?,
                etag.to_str()?
            );
            etags.push(etag);
        }
        Ok(etags)
    }

    #[cfg(feature = "e2e-flight-control")]
    fn document_identity(document: &Value) -> Result<(&str, &'static str)> {
        if let Some(id) = document.get("id").and_then(Value::as_str) {
            Ok((id, "instance"))
        } else {
            let id = document
                .get("$id")
                .and_then(Value::as_str)
                .and_then(|id| id.strip_prefix("gts://"))
                .context("event schema fixture id")?;
            Ok((id, "type_schema"))
        }
    }

    #[cfg(feature = "e2e-flight-control")]
    fn registry_row(id: &str, kind: &str, content: &Value) -> Value {
        let gts_namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"gts");
        json!({
            "gts_id": id,
            "gts_uuid": uuid::Uuid::new_v5(&gts_namespace, id.as_bytes()),
            "kind": kind,
            "lifecycle_status": "active",
            "ownership": "global",
            "content": content,
        })
    }

    #[cfg(feature = "e2e-flight-control")]
    pub(super) async fn admit_documents(
        &self,
        broker: &mut Process,
        documents: &[Value],
    ) -> Result<Vec<header::HeaderValue>> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let mut items = Vec::new();
        let mut results = Vec::new();
        for content in documents {
            let (gts_id, _) = Self::document_identity(content)?;
            items.push(json!({"gts_id": gts_id, "content": content}));
            results.push(json!({
                "gts_id": gts_id, "status": "succeeded", "resource_version": 1, "error": null,
            }));
        }
        timeout(STARTUP, async {
            broker.require_owned()?;
            let response = self
                .registry_request(Method::POST, REGISTRY_ENTITIES)?
                .header("Idempotency-Key", "cutover-fixture-registration")
                .json(&json!({"items": items}))
                .send()
                .await?;
            let status = response.status();
            let location = response.headers().get(header::LOCATION).cloned();
            let receipt = self.registry_json(response).await?;
            ensure!(
                status == StatusCode::ACCEPTED,
                "fixture submit returned {status}: {receipt}"
            );
            let operation_id: uuid::Uuid = receipt["operation_id"]
                .as_str()
                .context("registry receipt has no operation id")?
                .parse()?;
            let path = format!("/types-registry/v2/platform/operations/{operation_id}");
            let location = self.gateway.join(
                location
                    .context("registry receipt has no Location")?
                    .to_str()?,
            )?;
            assert_eq!(location, self.gateway.join(&path)?);
            loop {
                broker.require_owned()?;
                let response = self.registry_request(Method::GET, &path)?.send().await?;
                let status = response.status();
                let mime = response.headers().get(header::CONTENT_TYPE).cloned();
                let operation = self.registry_json(response).await?;
                assert_eq!(
                    (status, mime.as_ref().and_then(|v| v.to_str().ok())),
                    (StatusCode::OK, Some("application/json")),
                    "{operation}"
                );
                if operation["status"] == "completed" {
                    assert_eq!(operation["items"], json!(results), "{operation}");
                    println!(
                        "Core {} completed registry operation in {} ms: {operation}",
                        self.core_pid()?,
                        started.elapsed().as_millis()
                    );
                    break;
                }
                sleep(RECHECK).await;
            }
            let etags = self.registry_documents(documents).await?;
            broker.require_owned()?;
            Ok(etags)
        })
        .await
        .context("fixture registration did not complete before its deadline")?
    }

    #[cfg(feature = "e2e-flight-control")]
    pub(super) fn registry_request(
        &self,
        method: Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder> {
        self.core.verify_identity()?;
        Ok(self
            .client
            .request(method, self.gateway.join(path)?)
            .header("x-toolkit-internal-token", &self.workload))
    }

    #[cfg(feature = "e2e-flight-control")]
    pub(super) async fn registry_json(&self, response: reqwest::Response) -> Result<Value> {
        self.core.verify_identity()?;
        let body = response.text().await?;
        ensure!(
            ![OWNER, UNKNOWN, &self.workload]
                .iter()
                .any(|value| body.contains(value)),
            "credential in registry response"
        );
        Ok(serde_json::from_str(&body)?)
    }

    #[cfg(feature = "e2e-flight-control")]
    pub(super) async fn await_base_schemas(
        &self,
        broker: &mut Process,
    ) -> Result<Vec<header::HeaderValue>> {
        let started = Instant::now();
        let declarations = event_broker_sdk::gts_declarations();
        let ids: Vec<_> = declarations.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, [EVENT, TOPIC]);
        let admitted = timeout(STARTUP, async {
            let mut etags = Vec::new();
            for (id, schema) in declarations {
                let content: Value = serde_json::from_str(&schema)?;
                let path = format!("{REGISTRY_ENTITIES}/{id}?$select=content");
                loop {
                    broker.require_owned()?;
                    let response = self.registry_request(Method::GET, &path)?.send().await?;
                    let status = response.status();
                    let mime = response.headers().get(header::CONTENT_TYPE).cloned();
                    let etag = response.headers().get(header::ETAG).cloned();
                    let body = self.registry_json(response).await?;
                    if status == StatusCode::NOT_FOUND {
                        sleep(RECHECK).await;
                        continue;
                    }
                    ensure!(
                        status == StatusCode::OK,
                        "registry read for {id}: {status} {body}"
                    );
                    assert_eq!(
                        mime.as_ref().and_then(|v| v.to_str().ok()),
                        Some("application/json")
                    );
                    assert_eq!(body, Self::registry_row(&id, "type_schema", &content));
                    let etag = etag.context("selected schema must have an ETag")?;
                    broker.require_owned()?;
                    println!(
                        "Core {} observed broker {} schema {id} in {} ms, ETag {}: {body}",
                        self.core_pid()?,
                        broker.pid(),
                        started.elapsed().as_millis(),
                        etag.to_str()?,
                    );
                    etags.push(etag);
                    break;
                }
            }
            Ok(etags)
        })
        .await;
        match admitted {
            Ok(Ok(etags)) => Ok(etags),
            Ok(Err(error)) => Err(error.context(format!(
                "broker failed before base schema publication:\n{}",
                report_log(broker)
            ))),
            Err(_) => anyhow::bail!(
                "base schemas absent after {STARTUP:?}:\n{}",
                report_log(broker)
            ),
        }
    }

    #[cfg(feature = "e2e-flight-control")]
    pub(super) async fn await_catalogue(
        &self,
        broker: &mut Process,
        base: &str,
        documents: &[Value],
    ) -> Result<Vec<Value>> {
        let started = Instant::now();
        timeout(STARTUP, async {
            let mut pages = Vec::new();
            for document in documents {
                let (id, _) = Self::document_identity(document)?;
                let resource = if id.starts_with(TOPIC) {
                    "topics"
                } else {
                    "event-types"
                };
                let mut url = Url::parse(&format!("{base}/event-broker/v1/{resource}"))?;
                url.query_pairs_mut()
                    .append_pair("$filter", &format!("id eq '{id}'"));
                loop {
                    self.core.verify_identity()?;
                    broker.require_owned()?;
                    let response = self
                        .client
                        .get(url.clone())
                        .bearer_auth(OWNER)
                        .send()
                        .await?;
                    let status = response.status();
                    let body = self.registry_json(response).await?;
                    if status == StatusCode::SERVICE_UNAVAILABLE {
                        sleep(RECHECK).await;
                        continue;
                    }
                    assert_eq!(status, StatusCode::OK, "catalogue read for {id}: {body}");
                    let items = body["items"].as_array().context("catalogue page items")?;
                    if items.is_empty() {
                        sleep(RECHECK).await;
                        continue;
                    }
                    let [item] = items.as_slice() else {
                        anyhow::bail!("exact filter returned more than one entity: {body}");
                    };
                    assert_eq!(item["id"], id);
                    assert_eq!(
                        body["page_info"],
                        json!({"next_cursor": null, "prev_cursor": null, "limit": 25})
                    );
                    broker.require_owned()?;
                    println!(
                        "Broker {} served {id} in {} ms: {body}",
                        broker.pid(),
                        started.elapsed().as_millis()
                    );
                    pages.push(body);
                    break;
                }
            }
            Ok(pages)
        })
        .await
        .context("broker did not serve its fixture catalogue before the deadline")?
    }

    pub async fn check_merged_config_offline(&self) -> Result<()> {
        let invalid = json!({"mode":"cluster_ingest","process":{"cluster":{"mode":"memory"}}});
        let mut config: Value = serde_json::from_slice(&fs::read(&self.config)?)?;
        let gear = config["gears"]["event-broker"]
            .as_object_mut()
            .context("EB fixture configuration")?;
        let valid = gear.remove("config").context("local fixture gear config")?;
        let inherited = self.home.path().join("use-rendered-config.yaml");
        fs::write(&inherited, config.to_string())?;
        for (label, path, rendered, expected) in [
            ("local-role", &self.config, &invalid, 0),
            ("rendered-role", &inherited, &valid, 0),
            ("invalid-rendered-role", &inherited, &invalid, 1),
        ] {
            let mut cmd = clean_command(&self.broker_binary);
            cmd.args(["-vv", "check"])
                .env("TOOLKIT_CONFIG_PATH", path)
                .env(
                    "TOOLKIT_MODULE_CONFIG",
                    json!({"config":rendered}).to_string(),
                )
                .env("TOOLKIT_DIRECTORY_ENDPOINT", "invalid directory endpoint");
            let mut process = start_process(cmd, self.home.path(), label, &self.workload)?;
            assert_eq!(process.exited().await?.code(), Some(expected));
            let log = process.safe_log()?;
            if expected == 1 {
                ensure!(
                    log.contains(
                        "invalid composition configuration field: event-broker.process.cluster"
                    ),
                    "merged role rejection"
                );
            }
        }
        Ok(())
    }

    pub fn broker(&self, name: &str, args: &[&str], endpoint: Option<&str>) -> Result<Process> {
        let mut cmd = clean_command(&self.broker_binary);
        cmd.arg("--config")
            .arg(&self.config)
            .args(args)
            .env("TOOLKIT_DIRECTORY_ENDPOINT", &self.grpc);
        if let Some(endpoint) = endpoint {
            cmd.env("E2E_FLIGHT_CONTROL_ENDPOINT", endpoint);
        }
        start_process(cmd, self.home.path(), name, &self.workload)
    }

    pub async fn refusal_exit(&self, broker: &mut Process) -> Result<ExitStatus> {
        let until = Instant::now() + STARTUP;
        let url = format!("{}/event-broker/v1/consumer-groups", self.base);
        loop {
            if let Some(status) = broker.try_exit()? {
                return Ok(status);
            }
            if let Ok(response) = self.client.get(&url).bearer_auth(OWNER).send().await
                && response.status().is_success()
            {
                let page = response.json::<Value>().await?;
                assert_eq!(
                    page,
                    json!({"items":[],"page_info":{"limit":25,"next_cursor":null,"prev_cursor":null}})
                );
                anyhow::bail!(
                    "expected startup refusal, observed HTTP 200 and complete authenticated empty owner page: {page}"
                );
            }
            ensure!(Instant::now() < until, "broker neither refused nor served");
            sleep(RECHECK).await;
        }
    }

    pub fn finish(mut self) -> Result<()> {
        self.core.stop()?;
        self.core.safe_log()?;
        Ok(())
    }

    #[cfg(feature = "e2e-flight-control")]
    #[allow(
        dead_code,
        reason = "standalone and rebalance require a clean exit on completion"
    )]
    pub(super) async fn finish_selected(&mut self) -> Result<()> {
        let stopped = self.core.finish().await;
        let output = self.core.safe_log();
        let shown = output
            .as_ref()
            .map_or_else(|error| format!("log withheld: {error}"), Clone::clone);
        stopped.with_context(|| format!("Core shutdown failed:\n{shown}"))?;
        output.map(|_| ())
    }
}

#[cfg(feature = "e2e-flight-control")]
#[expect(
    clippy::doc_markdown,
    clippy::trivially_copy_pass_by_ref,
    reason = "Prost generates the enum documentation and conversion methods"
)]
pub mod auth_wire {
    tonic::include_proto!("test_flight_control.v1");
}

#[cfg(feature = "e2e-flight-control")]
impl std::fmt::Debug for auth_wire::AuthenticateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthenticateRequest")
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "e2e-flight-control")]
impl Pair {
    pub async fn remote_cluster(&self) -> Result<(Process, String)> {
        let binary = binary::env_path("E2E_REMOTE_FLIGHT_CONTROL_BINARY", "remote cluster tests")?;
        let home = self.home.create_dir("remote-cluster")?;
        let auth =
            json!({"provider":"shared_secret","secret":self.workload,"peer_name":"e2e-platform"});
        let mut cfg = core_config(&home, &auth);
        cfg["gears"]["cluster"] = json!({"config":{"profiles":{
            "orders":{"cache":{"provider":"standalone"}},
            "event-broker":{"cache":{"provider":"standalone"}}
        }}});
        let path = home.join("config.yaml");
        fs::write(&path, cfg.to_string())?;
        let mut cmd = clean_command(Path::new(&binary));
        cmd.arg("--config").arg(path).arg("run");
        let mut process = start_process(cmd, &home, "remote", &self.workload)?;
        let (endpoint, _) = admitted(&mut process, &self.client, &self.workload).await?;
        Ok((process, endpoint))
    }

    pub fn broker_config(&self) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(&self.config)?)?)
    }

    pub fn write_broker_config(&self, config: &Value) -> Result<()> {
        Ok(fs::write(&self.config, config.to_string())?)
    }

    pub fn rendered_broker(
        &self,
        name: &str,
        directory: &str,
        rendered: &Value,
    ) -> Result<Process> {
        let mut cmd = clean_command(&self.broker_binary);
        cmd.arg("--config")
            .arg(&self.config)
            .args(["--e2e-flight-control", "run"])
            .env("TOOLKIT_DIRECTORY_ENDPOINT", directory)
            .env("E2E_FLIGHT_CONTROL_ENDPOINT", &self.grpc)
            .env("TOOLKIT_MODULE_CONFIG", rendered.to_string());
        start_process(cmd, self.home.path(), name, &self.workload)
    }

    pub async fn subscription(&self, base: &str) -> Result<String> {
        let group = self
            .client
            .post(format!("{base}/event-broker/v1/consumer-groups"))
            .bearer_auth(OWNER)
            .send()
            .await?;
        ensure!(
            group.status() == reqwest::StatusCode::CREATED,
            "group creation returned {}",
            group.status()
        );
        let group = group
            .headers()
            .get("location")
            .context("group Location")?
            .to_str()?
            .rsplit('/')
            .next()
            .context("group id")?;
        let subscription = self
            .client
            .post(format!("{base}/event-broker/v1/subscriptions"))
            .bearer_auth(OWNER)
            .json(
                &json!({"consumer_group":group,"client_agent":"cutover-stream",
                "interests":[],"session_timeout":"PT120S"}),
            )
            .send()
            .await?;
        if subscription.status() != reqwest::StatusCode::CREATED {
            let status = subscription.status();
            let problem = subscription.text().await?;
            ensure!(
                [OWNER, UNKNOWN, &self.workload]
                    .into_iter()
                    .all(|marker| !problem.contains(marker)),
                "credential in subscription problem"
            );
            anyhow::bail!("subscription creation returned {status}: {problem}");
        }
        let id = subscription
            .headers()
            .get("location")
            .context("subscription Location")?
            .to_str()?
            .rsplit('/')
            .next()
            .context("subscription id")?
            .parse::<uuid::Uuid>()?;
        Ok(format!(
            "{base}/event-broker/v1/events:sse?subscription={id}"
        ))
    }

    pub fn stop_core(&mut self) -> Result<()> {
        self.core.stop()
    }

    #[cfg(unix)]
    pub async fn legacy_gateway(&self) -> Result<(Process, String)> {
        let binary = binary::env_path("E2E_LEGACY_GATEWAY_BINARY", "the paired MIME test")?;
        let core: Value = serde_json::from_slice(&fs::read(
            self.home.path().join("flight-control/config.yaml"),
        )?)?;
        let addr = ports::free_loopback_addr()?;
        let home = self.home.create_dir("legacy-gateway")?;
        let mut cfg = self.broker_config()?;
        cfg["server"]["home_dir"] = json!(home);
        for gear in [
            "api-gateway",
            "types-registry",
            "authn-resolver",
            "static-authn-plugin",
        ] {
            cfg["gears"][gear] = core["gears"][gear].clone();
        }
        cfg["gears"]["api-gateway"]["config"]["bind_addr"] = json!(addr.to_string());
        cfg["gears"]["cluster"] =
            json!({"config":{"profiles":{"event-broker":{"cache":{"provider":"standalone"}}}}});
        cfg["gears"]["authz-resolver"] = json!({"config":{"vendor":"constructorfabric"}});
        cfg["gears"]["static-authz-plugin"] =
            json!({"config":{"vendor":"constructorfabric","priority":100}});
        let path = home.join("config.yaml");
        fs::write(&path, cfg.to_string())?;
        let mut cmd = clean_command(Path::new(&binary));
        cmd.arg("--config").arg(&path).arg("run");
        let mut process = start_process(cmd, &home, "gateway-comparator", &self.workload)?;
        let base = format!("http://{addr}");
        let deadline = Instant::now() + STARTUP;
        loop {
            process.require_live()?;
            let log = process.safe_log()?;
            let bound = log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|event| {
                    event["fields"]["message"]
                        == "REST host endpoint published for directory registration"
                        && event["fields"]["endpoint"] == base
                });
            if bound
                && let Ok(response) = self
                    .client
                    .get(format!("{base}/event-broker/v1/consumer-groups"))
                    .bearer_auth(OWNER)
                    .send()
                    .await
                && response.status() == 200
            {
                assert_eq!(
                    response.json::<Value>().await?,
                    json!({"items":[],"page_info":{"limit":25,"next_cursor":null,"prev_cursor":null}})
                );
                process.verify_identity()?;
                println!(
                    "Legacy gateway {} --config {} run, owned address {base}",
                    process.executable().display(),
                    path.display()
                );
                return Ok((process, base));
            }
            ensure!(
                Instant::now() < deadline,
                "legacy gateway did not publish its own listener and serve owner page"
            );
            sleep(RECHECK).await;
        }
    }

    pub async fn restart_core(&mut self) -> Result<()> {
        let home = self.home.path().join("flight-control");
        let config = home.join("config.yaml");
        let mut value: Value = serde_json::from_slice(&fs::read(&config)?)?;
        let grpc = Url::parse(&self.grpc)?;
        value["gears"]["grpc-hub"]["config"]["listen_addr"] =
            grpc.socket_addrs(|| None)?[0].to_string().into();
        value["gears"]["api-gateway"]["config"]["bind_addr"] =
            self.gateway.socket_addrs(|| None)?[0].to_string().into();
        fs::write(&config, value.to_string())?;
        let mut cmd = clean_command(self.core.executable());
        cmd.arg("--config").arg(config).arg("run");
        self.core = start_process(cmd, &home, "restarted-flight-control", &self.workload)?;
        let (grpc, gateway) = admitted(&mut self.core, &self.client, &self.workload).await?;
        assert_eq!((grpc, gateway), (self.grpc.clone(), self.gateway.clone()));
        Ok(())
    }

    pub fn core_log(&self) -> Result<String> {
        self.core.safe_log()
    }

    /// Attaches the broker's credential-checked log to a startup failure as
    /// error context; a log that carries a test credential is replaced by the
    /// one-line redaction notice, never printed.
    fn with_broker_log(broker: &Process, error: anyhow::Error) -> anyhow::Error {
        let context = match broker.safe_log() {
            Ok(log) => format!("owned broker log:\n{log}"),
            Err(error) => format!("owned broker log withheld: {error}"),
        };
        error.context(context)
    }

    /// Writes the Pair's broker and Core logs to `out` for a failing test.
    /// Each log is credential-checked; a withheld log becomes a one-line
    /// notice. A write error is reported on stderr and not returned, so the
    /// scenario's own failure always reaches the caller.
    fn print_failure_logs(&self, broker: &Process, out: &mut impl Write) {
        let report = failure::render_logs([
            ("owned broker", broker.safe_log()),
            ("Core", self.core_log()),
        ]);
        failure::print_report(out, &report);
    }

    /// Runs a test scenario against `broker` and prints the Pair's logs when
    /// the scenario fails, so a failed assertion leaves the same evidence as a
    /// returned error. The logs go to `out`.
    ///
    /// # Errors
    ///
    /// Returns the scenario's own error, unchanged, after the logs print.
    ///
    /// # Panics
    ///
    /// Resumes the scenario's own panic, with its original payload, after the
    /// logs print.
    pub async fn run_with_failure_logs<T>(
        &self,
        broker: &mut Process,
        out: &mut impl Write,
        scenario: impl AsyncFnOnce(&mut Process) -> Result<T>,
    ) -> Result<T> {
        let outcome = failure::catch_panics(scenario(&mut *broker)).await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                self.print_failure_logs(broker, out);
                Err(error)
            }
            Err(payload) => {
                self.print_failure_logs(broker, out);
                std::panic::resume_unwind(payload)
            }
        }
    }

    pub async fn authenticated_page(
        &self,
        broker: &mut Process,
    ) -> Result<(String, reqwest::Response)> {
        let until = Instant::now() + STARTUP;
        loop {
            if let Err(error) = broker.require_live() {
                return Err(Self::with_broker_log(broker, error));
            }
            if let Some(addr) = broker.bound_http()? {
                let base = format!("http://{addr}");
                let groups = format!("{base}/event-broker/v1/consumer-groups");
                if let Ok(response) = self.client.get(groups).bearer_auth(OWNER).send().await
                    && response.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE
                {
                    if let Err(error) = broker.require_live() {
                        return Err(Self::with_broker_log(broker, error));
                    }
                    return Ok((base, response));
                }
            }
            if Instant::now() >= until {
                return Err(Self::with_broker_log(
                    broker,
                    anyhow::anyhow!("broker did not serve the authenticated route"),
                ));
            }
            sleep(RECHECK).await;
        }
    }

    pub fn fixture_denial_traces(&self) -> Result<Vec<Option<String>>> {
        let mut traces = Vec::new();
        for event in self
            .core
            .safe_log()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            // An unknown bearer is an answer, not a failure: the resolver logs it as a
            // secret-free rejection (operation and reason only).
            if event["fields"]["message"] != "authn_resolver rejected the credential"
                || event["fields"]["operation"] != "authenticate"
            {
                continue;
            }
            let span = event["spans"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(std::iter::once(&event["span"]))
                .find(|span| span["name"] == "fixture_bearer_validation")
                .context("Core denial lacks fixture span")?;
            ensure!(
                span["trace_id"] == span["parent.trace_id"],
                "inconsistent fixture trace fields"
            );
            traces.push(span["trace_id"].as_str().map(str::to_owned));
        }
        Ok(traces)
    }

    pub async fn assert_unknown_bearer_refused(&self) -> Result<()> {
        use auth_wire::authenticate_response::Outcome;
        use auth_wire::bearer_validation_client::BearerValidationClient;
        use auth_wire::{AuthenticateRequest, AuthenticateResponse, Failure};
        let transport = tonic::transport::Endpoint::from_shared(self.grpc.clone())?
            .timeout(Duration::from_secs(3))
            .connect_timeout(Duration::from_secs(3))
            .connect()
            .await?;
        let mut client = BearerValidationClient::new(transport);
        let mut request = tonic::Request::new(AuthenticateRequest {
            bearer_token: UNKNOWN.into(),
        });
        request
            .metadata_mut()
            .insert("x-toolkit-internal-token", self.workload.parse()?);
        assert_eq!(
            client.authenticate(request).await?.into_inner(),
            AuthenticateResponse {
                outcome: Some(Outcome::Failure(Failure::InvalidToken as i32))
            }
        );
        Ok(())
    }
}

#[cfg(feature = "e2e-flight-control")]
pub mod raw_grpc {
    use bytes::{Buf, BufMut, Bytes};
    use tonic::{
        Status,
        codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    };
    // Forward the original protobuf bytes so the observed RPC retains every application field.
    #[derive(Clone, Copy)]
    pub struct Wire;
    impl Encoder for Wire {
        type Item = Bytes;
        type Error = Status;
        fn encode(&mut self, item: Bytes, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
            dst.put(item);
            Ok(())
        }
    }
    impl Decoder for Wire {
        type Item = Bytes;
        type Error = Status;
        fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
            Ok(Some(src.copy_to_bytes(src.remaining())))
        }
    }
    impl Codec for Wire {
        type Encode = Bytes;
        type Decode = Bytes;
        type Encoder = Wire;
        type Decoder = Wire;
        fn encoder(&mut self) -> Wire {
            Wire
        }
        fn decoder(&mut self) -> Wire {
            Wire
        }
    }
}

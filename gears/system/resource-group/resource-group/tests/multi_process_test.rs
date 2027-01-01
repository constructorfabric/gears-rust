#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::doc_markdown
)]
//! The resource-group contracts between operating-system processes (#6284).
//!
//! Every test starts the gear in a process of its own: this test executable
//! runs again as [`server_process`], where the real `ResourceGroup` gear goes
//! through `HostRuntime::run_oop_serving` (discovery, migrations on a `SQLite`
//! file, GTS publication, `init`, route composition, two-plane route auth).
//! The generated REST clients run in a third process, [`client_process`]. Only
//! HTTP connects them. The PDP, the types registry and the two authenticators
//! are test doubles inside the server process.
//!
//! What a peer of another release can observe is pinned by two recordings
//! under `tests/fixtures/multi_process`, taken from the gear before its routes
//! moved to `#[toolkit::provides(expose = [rest])]`: the OpenAPI document and
//! the raw responses to [`cases`], malformed requests included. A missing
//! recording fails the test and is not replaced. When a change of the HTTP API
//! is intended, run the test with `RG_MP_RECORD=1`: it rewrites the recordings
//! and fails, so that the difference is reviewed.
//!
//! [`interoperates_with_another_release`] runs old and new code against each
//! other, in both directions. The other side is this test built with the gear
//! of another revision, which `build_multi_process_peer.sh` does:
//!
//! ```sh
//! bash gears/system/resource-group/resource-group/tests/build_multi_process_peer.sh <revision>
//! cargo test -p cf-gears-resource-group --test multi_process_test -- \
//!     --ignored --exact interoperates_with_another_release
//! ```

mod common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use resource_group::ResourceGroup;
use resource_group_sdk::odata::{GroupFilterField, HierarchyFilterField, MembershipFilterField};
use resource_group_sdk::{
    CreateGroupRequest, MAX_MEMBERSHIP_RESOURCE_ID_BYTES, PlatformResourceGroupReadApi,
    PlatformResourceGroupReadApiRestClient, PlatformResourceGroupReadApiRestResolvingClient,
    ResourceGroupApi, ResourceGroupApiRestClient, ResourceGroupApiRestResolvingClient,
    UpdateGroupRequest,
};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;
use toolkit::directory::{
    DirectoryClient, RegisterAck, RegisterInstanceInfo, RegistrationLease, ReportedState,
    ServiceEndpoint, ServiceInstanceInfo,
};
use toolkit::discovery::StaticEndpointResolver;
use toolkit::registry::GearRegistry;
use toolkit::runtime::{HostRuntime, OopServeOptions};
use toolkit::{ClientHub, ConfigProvider, DbOptions};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, InternalTokenProvider};
use toolkit_contract::wiring::ClientTuning;
use toolkit_gts::gts_id;
use toolkit_odata::ast::{CompareOperator, Expr, Value as ODataValue};
use toolkit_odata::filter::FilterField;
use toolkit_odata::{CursorV1, ODataQuery};
use toolkit_security::{
    AuthNError, BearerAuthenticator, DynBearerAuthenticator, DynInternalAuthenticator,
    PlatformSecurityContext, SecurityContext, SharedSecretInternalAuthenticator,
};
use uuid::Uuid;

/// Bound of every wait on another process.
const BOUND: Duration = Duration::from_secs(60);
/// Pause between two looks at a process that is starting.
const POLL: Duration = Duration::from_millis(20);

/// Set in a child process: its working directory, owned by the parent.
const DIR_VAR: &str = "RG_MP_DIR";
/// `gears.resource-group` configuration of a server process, as JSON.
const CONFIG_VAR: &str = "RG_MP_CONFIG";
/// Base URL a client process calls.
const TARGET_VAR: &str = "RG_MP_TARGET";
/// Set to `1` to rewrite the recordings.
const RECORD_VAR: &str = "RG_MP_RECORD";
/// This test's executable built at another revision.
const PEER: &str = concat!(env!("CARGO_TARGET_TMPDIR"), "/rg-mp-peer");

const INTERNAL_TOKEN: &str = "rg-mp-internal-token";
const BEARER_A: &str = "rg-mp-bearer-tenant-a";
const BEARER_B: &str = "rg-mp-bearer-tenant-b";
const TENANT_A: Uuid = Uuid::from_u128(0xA);
const TENANT_B: Uuid = Uuid::from_u128(0xB);

/// The RG types every server process knows.
const ROOT_TYPE: &str = gts_id!("cf.core.rg.group.v2~x.test.mp.root.v1~");
const CHILD_TYPE: &str = gts_id!("cf.core.rg.group.v2~x.test.mp.child.v1~");
const MEMBER_TYPE: &str = gts_id!("cf.core.rg.group.v2~x.test.mp.member.v1~");

// -- Server process --

/// Maps each test bearer to its tenant; every other token is invalid.
struct StubBearer;

impl BearerAuthenticator for StubBearer {
    async fn authenticate(&self, token: &str) -> Result<SecurityContext, AuthNError> {
        let tenant = match token {
            BEARER_A => TENANT_A,
            BEARER_B => TENANT_B,
            _ => return Err(AuthNError::InvalidToken),
        };
        Ok(SecurityContext::builder()
            .subject_id(Uuid::from_u128(0x5))
            .subject_tenant_id(tenant)
            .bearer_token(SecretString::from(token.to_owned()))
            .build()
            .expect("a tenant context"))
    }
}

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
    ) -> anyhow::Result<RegisterAck> {
        anyhow::bail!("no directory")
    }
    async fn deregister_instance(
        &self,
        _gear: &str,
        _instance: &str,
        _lease: RegistrationLease,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn heartbeat(
        &self,
        _gear: &str,
        _instance: &str,
        _lease: RegistrationLease,
        _reported: Option<ReportedState>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct FixedConfig(Value);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        (gear == ResourceGroup::MODULE_NAME).then_some(&self.0)
    }
}

/// The types a server process resolves, in its own types registry.
fn publish_types() {
    for (code, can_be_root, parents, members) in [
        (MEMBER_TYPE, true, vec![], vec![]),
        (ROOT_TYPE, true, vec![], vec![]),
        (CHILD_TYPE, false, vec![ROOT_TYPE], vec![MEMBER_TYPE]),
    ] {
        common::publish_type(common::CreateTypeRequest {
            code: code.to_owned(),
            can_be_root,
            allowed_parent_types: parents.into_iter().map(str::to_owned).collect(),
            allowed_membership_types: members.into_iter().map(str::to_owned).collect(),
            metadata_schema: None,
        });
    }
}

/// The out-of-process host with every gear linked into this executable, which
/// is resource-group alone. Serves until its standard input closes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a child process of the other tests"]
async fn server_process() {
    let Some(dir) = std::env::var_os(DIR_VAR).map(PathBuf::from) else {
        return;
    };
    let config: Value = serde_json::from_str(&std::env::var(CONFIG_VAR).unwrap()).unwrap();

    publish_types();
    let hub = Arc::new(ClientHub::new());
    common::types_registry().install(&hub);
    hub.register::<dyn AuthZResolverApi>(common::allow_all_authz());

    let dsn = format!("sqlite://{}", dir.join("rg.db").display());
    let database = figment::Figment::new().merge(figment::providers::Serialized::defaults(json!({
        "gears": { "resource-group": { "database": { "dsn": dsn } } }
    })));
    let databases = toolkit_db::DbManager::from_figment(database, dir.clone()).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut options = OopServeOptions::new(
        ResourceGroup::MODULE_NAME.to_owned(),
        "rg-mp".to_owned(),
        format!("http://{addr}"),
        addr,
        Arc::new(NoDirectory),
    )
    .with_listener(listener);
    options.bearer_authenticator = Some(DynBearerAuthenticator::new(StubBearer));
    options.internal_authenticator = Some(DynInternalAuthenticator::new(
        SharedSecretInternalAuthenticator::try_new(
            SecretString::from(INTERNAL_TOKEN.to_owned()),
            "rg-mp".to_owned(),
        )
        .unwrap(),
    ));

    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    std::thread::spawn(move || {
        // End of input, or an error: the parent is gone either way.
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).ok();
        stop.cancel();
    });
    // Renamed into place, so the parent never reads half an address.
    std::fs::write(dir.join("addr.tmp"), addr.to_string()).unwrap();
    std::fs::rename(dir.join("addr.tmp"), dir.join("addr")).unwrap();

    HostRuntime::new(
        GearRegistry::discover_and_build().unwrap(),
        Arc::new(FixedConfig(config)),
        DbOptions::Manager(Arc::new(databases)),
        hub,
        cancel,
        Uuid::new_v4(),
        None,
    )
    .run_oop_serving(options)
    .await
    .unwrap();
}

// -- Child processes --

/// This executable, or the one built at another revision.
#[derive(Clone, Copy)]
enum Release {
    This,
    Peer,
}

impl Release {
    fn executable(self) -> PathBuf {
        match self {
            Self::This => std::env::current_exe().unwrap(),
            Self::Peer => PathBuf::from(PEER),
        }
    }
}

struct Child {
    process: tokio::process::Child,
    dir: tempfile::TempDir,
}

impl Child {
    /// Run the ignored test `role` of `release` in a process of its own.
    fn spawn(release: Release, role: &str, vars: &[(&str, String)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = std::fs::File::create(dir.path().join("log")).unwrap();
        let process = tokio::process::Command::new(release.executable())
            .args([role, "--exact", "--ignored", "--nocapture"])
            .env(DIR_VAR, dir.path())
            .envs(vars.iter().map(|(name, value)| (*name, value)))
            .stdin(Stdio::piped())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap_or_else(|error| panic!("{}: {error}", release.executable().display()));
        Self { process, dir }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }

    async fn exit(&mut self) -> ExitStatus {
        let Ok(status) = tokio::time::timeout(BOUND, self.process.wait()).await else {
            panic!("the child does not exit:\n{}", self.log());
        };
        status.unwrap()
    }

    /// Wait for a normal end of the child's one test.
    async fn succeeded(mut self) {
        let status = self.exit().await;
        let log = self.log();
        assert!(
            status.success() && log.contains("test result: ok. 1 passed"),
            "the child ended with {status}:\n{log}"
        );
    }
}

struct Server {
    child: Child,
    addr: SocketAddr,
}

impl Server {
    async fn start(release: Release) -> Self {
        Self::start_with(release, json!({ "config": {} })).await
    }

    /// Start a server process and wait until it serves the gear's routes.
    async fn start_with(release: Release, config: Value) -> Self {
        let vars = [(CONFIG_VAR, config.to_string())];
        let mut child = Child::spawn(release, "server_process", &vars);
        let file = child.dir.path().join("addr");
        let ready = tokio::time::timeout(BOUND, async {
            loop {
                if let Some(status) = child.process.try_wait().unwrap() {
                    panic!("the server ended with {status}:\n{}", child.log());
                }
                if let Ok(addr) = std::fs::read_to_string(&file) {
                    let addr: SocketAddr = addr.parse().unwrap();
                    // Refused with 401 once the routes are attached, 503 before.
                    let probe = Case::get("probe", "/resource-group/v1/groups").auth(Auth::None);
                    if probe.send(addr).await.is_ok_and(|r| r.status == 401) {
                        return addr;
                    }
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await;
        let Ok(addr) = ready else {
            panic!("the server does not start:\n{}", child.log());
        };
        Self { child, addr }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Close the server's input: it drains, stops its gears and exits.
    async fn stop(mut self) {
        drop(self.child.process.stdin.take());
        self.child.succeeded().await;
    }
}

// -- Raw HTTP --

#[derive(Clone, Copy)]
enum Auth {
    None,
    Bearer(&'static str),
    Internal(&'static str),
    Both,
}

/// One request, written to the socket as given.
#[derive(Clone)]
struct Case {
    name: String,
    method: &'static str,
    /// `{cursor}` stands for `next_cursor` of the previous response.
    path: String,
    auth: Auth,
    headers: Vec<(&'static str, String)>,
    body: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
}

/// JSON bodies are equal by value: the order of their keys depends on whether
/// the build turns on `preserve_order` of `serde_json`. All else is exact.
impl PartialEq for Response {
    fn eq(&self, other: &Self) -> bool {
        let json = |response: &Self| -> Option<Value> {
            let media_type = response.headers.get("content-type")?;
            let text = media_type.contains("json").then_some(&response.body)?;
            serde_json::from_str(text).ok()
        };
        self.status == other.status
            && self.headers == other.headers
            && (self.body == other.body
                || json(self).is_some_and(|value| Some(value) == json(other)))
    }
}

impl Case {
    fn new(name: impl Into<String>, method: &'static str, path: impl Into<String>) -> Self {
        let path = path.into();
        let auth = if path.starts_with("/resource-group/v1/platform") {
            Auth::Internal(INTERNAL_TOKEN)
        } else {
            Auth::Bearer(BEARER_A)
        };
        Self {
            name: name.into(),
            method,
            path,
            auth,
            headers: Vec::new(),
            body: None,
        }
    }

    fn get(name: impl Into<String>, path: impl Into<String>) -> Self {
        Self::new(name, "GET", path)
    }

    fn auth(mut self, auth: Auth) -> Self {
        self.auth = auth;
        self
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    /// A body labelled as JSON, well-formed or not.
    fn json(self, body: impl ToString) -> Self {
        self.header("Content-Type", "application/json").body(body)
    }

    #[allow(clippy::needless_pass_by_value)] // callers pass literals and `json!` values
    fn body(mut self, body: impl ToString) -> Self {
        self.body = Some(body.to_string());
        self
    }

    async fn send(&self, addr: SocketAddr) -> std::io::Result<Response> {
        let mut request = format!(
            "{} {} HTTP/1.1\r\nHost: rg.test\r\nConnection: close\r\n",
            self.method, self.path
        );
        let mut line = |name: &str, value: &str| {
            request.extend([name, ": ", value, "\r\n"]);
        };
        if let Auth::Bearer(token) = self.auth {
            line("Authorization", &format!("Bearer {token}"));
        }
        if let Auth::Internal(token) = self.auth {
            line("X-ToolKit-Internal-Token", token);
        }
        if let Auth::Both = self.auth {
            line("Authorization", &format!("Bearer {BEARER_A}"));
            line("X-ToolKit-Internal-Token", INTERNAL_TOKEN);
        }
        for (name, value) in &self.headers {
            line(name, value);
        }
        if let Some(body) = &self.body {
            line("Content-Length", &body.len().to_string());
        }
        request.push_str("\r\n");
        request.push_str(self.body.as_deref().unwrap_or_default());

        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut bytes = Vec::new();
        tokio::time::timeout(BOUND, stream.read_to_end(&mut bytes))
            .await
            .unwrap_or_else(|_| panic!("`{}` was not answered", self.name))?;
        let text = String::from_utf8(bytes).expect("a UTF-8 response");
        let (head, body) = text.split_once("\r\n\r\n").expect("a response head");
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse().ok())
            .expect("a status line");
        let headers = lines
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
            // They differ per response, or repeat what the body shows.
            .filter(|(name, _)| {
                !["date", "x-request-id", "connection", "content-length"].contains(&name.as_str())
            })
            .collect();
        Ok(Response {
            status,
            headers,
            body: body.to_owned(),
        })
    }
}

/// Percent-encode everything but unreserved characters.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

const ROOT: &str = "01980000-0000-7000-8000-000000000001";
const CHILD: &str = "01980000-0000-7000-8000-000000000002";
const SIBLING: &str = "01980000-0000-7000-8000-000000000003";
const ABSENT: &str = "01980000-0000-7000-8000-0000000000ff";

/// Requests in the order they are sent: later ones see the state left by
/// earlier ones. Ids are supplied by the caller, so the responses repeat.
fn cases() -> Vec<Case> {
    let mut all = Vec::new();
    create_and_update_cases(&mut all);
    read_cases(&mut all);
    membership_cases(&mut all);
    list_cases(&mut all);
    routing_cases(&mut all);
    delete_cases(&mut all);
    all
}

fn create_and_update_cases(all: &mut Vec<Case>) {
    let groups = "/resource-group/v1/groups";
    let post = |name: &str| Case::new(format!("create: {name}"), "POST", groups);
    all.extend([
        post("root").json(json!({"id": ROOT, "type": ROOT_TYPE, "name": "Root"})),
        post("child").json(json!({
            "id": CHILD, "type": CHILD_TYPE, "name": "Child", "parent_id": ROOT,
            "metadata": {"k": "v", "nested": {"n": null}}
        })),
        post("unknown field, null metadata").json(json!({
            "id": SIBLING, "type": CHILD_TYPE, "name": "Sibling", "parent_id": ROOT,
            "metadata": null, "tenant_id": TENANT_A, "extra": 1
        })),
        post("duplicate id").json(json!({"id": ROOT, "type": ROOT_TYPE, "name": "Again"})),
        post("child type without a parent").json(json!({"type": CHILD_TYPE, "name": "Orphan"})),
        post("type outside the RG namespace").json(json!({"type": "invalid", "name": "x"})),
        post("empty name").json(json!({"type": ROOT_TYPE, "name": ""})),
        post("malformed JSON").json(r#"{"type": "#),
        post("missing name").json(json!({"type": ROOT_TYPE})),
        post("missing type").json(json!({"name": "x"})),
        post("array for an object").json("[]"),
        post("number for an object").json("1"),
        post("wrong field type").json(json!({"type": ROOT_TYPE, "name": 1})),
        post("malformed id").json(json!({"id": "x", "type": ROOT_TYPE, "name": "x"})),
        post("empty body").json(""),
        post("no content type").body(r#"{"type": "x", "name": "x"}"#),
        post("text content type")
            .header("Content-Type", "text/plain")
            .body("x"),
        post("oversized")
            .header("Content-Type", "application/json")
            .header("Content-Length", (32 * 1024 * 1024).to_string()),
        post("no credentials")
            .auth(Auth::None)
            .json(json!({"type": ROOT_TYPE, "name": "x"})),
    ]);

    let put = |name: &str, id: &str| {
        Case::new(format!("update: {name}"), "PUT", format!("{groups}/{id}"))
    };
    let body = json!({"name": "Root 2", "parent_id": null, "metadata": null});
    all.extend([
        put("root", ROOT).json(&body),
        put("metadata", ROOT).json(json!({"name": "Root 2", "parent_id": null, "metadata": [1]})),
        put("absent", ABSENT).json(&body),
        put("malformed id", "x").json(&body),
        put("malformed JSON", ROOT).json(r#"{"name": "#),
        put("missing name", ROOT).json(json!({"parent_id": null, "metadata": null})),
        put("missing nullable fields", ROOT).json(json!({"name": "Root 3"})),
        put("array for an object", ROOT).json("[]"),
        put("wrong field type", ROOT).json(json!({"name": [], "parent_id": null})),
        put("type is ignored", ROOT).json(
            json!({"name": "Root 4", "parent_id": null, "metadata": null, "type": CHILD_TYPE}),
        ),
        put("no content type", ROOT).body(&body),
        put("empty body", ROOT).json(""),
        put("another tenant", ROOT)
            .auth(Auth::Bearer(BEARER_B))
            .json(&body),
    ]);
}

fn read_cases(all: &mut Vec<Case>) {
    for (plane, base) in [
        ("tenant", "/resource-group/v1"),
        ("platform", "/resource-group/v1/platform"),
    ] {
        let get =
            |name: &str, path: &str| Case::get(format!("{plane}: {name}"), format!("{base}{path}"));
        for suffix in ["", "/descendants", "/ancestors"] {
            let of = |id: &str| format!("/groups/{id}{suffix}");
            all.extend([
                get(&format!("read{suffix} of the root"), &of(ROOT)),
                get(&format!("read{suffix} of the child"), &of(CHILD)),
                get(&format!("read{suffix} of an absent group"), &of(ABSENT)),
                get(&format!("read{suffix} of a malformed id"), &of("x")),
                get(&format!("read{suffix} of an encoded id"), &of("%ff")),
            ]);
            for (credentials, auth) in [
                ("no credentials", Auth::None),
                ("both credentials", Auth::Both),
                ("bearer A", Auth::Bearer(BEARER_A)),
                ("bearer B", Auth::Bearer(BEARER_B)),
                ("a wrong bearer", Auth::Bearer("wrong")),
                ("the internal token", Auth::Internal(INTERNAL_TOKEN)),
                ("a wrong internal token", Auth::Internal("wrong")),
            ] {
                all.push(get(&format!("read{suffix} with {credentials}"), &of(ROOT)).auth(auth));
            }
        }
        for path in ["/groups", "/memberships"] {
            for (credentials, auth) in [
                ("no credentials", Auth::None),
                ("bearer A", Auth::Bearer(BEARER_A)),
                ("bearer B", Auth::Bearer(BEARER_B)),
                ("the internal token", Auth::Internal(INTERNAL_TOKEN)),
            ] {
                all.push(get(&format!("list {path} with {credentials}"), path).auth(auth));
            }
        }
    }
}

fn membership_cases(all: &mut Vec<Case>) {
    let base = "/resource-group/v1/memberships";
    let member = encode(MEMBER_TYPE);
    let long = "r".repeat(MAX_MEMBERSHIP_RESOURCE_ID_BYTES + 1);
    for (verb, method) in [("add", "POST"), ("remove", "DELETE")] {
        let case = |name: &str, path: String| {
            Case::new(
                format!("membership: {verb} {name}"),
                method,
                format!("{base}/{path}"),
            )
        };
        all.extend([
            case("one", format!("{CHILD}/{member}/res-1")),
            case("the same again", format!("{CHILD}/{member}/res-1")),
            case("an encoded id", format!("{CHILD}/{member}/a%2Fb%20%C3%A4")),
            case(
                "a type not allowed",
                format!("{CHILD}/{}/r", encode(ROOT_TYPE)),
            ),
            case("a malformed type", format!("{CHILD}/x/r")),
            case("to an absent group", format!("{ABSENT}/{member}/r")),
            case("to a malformed group", format!("x/{member}/r")),
            case("an oversized id", format!("{CHILD}/{member}/{long}")),
            case("without credentials", format!("{CHILD}/{member}/r")).auth(Auth::None),
            case("as another tenant", format!("{CHILD}/{member}/r")).auth(Auth::Bearer(BEARER_B)),
        ]);
    }
    let add = |id: &str| {
        Case::new(
            format!("membership: add {id}"),
            "POST",
            format!("{base}/{CHILD}/{member}/{id}"),
        )
    };
    let family = |name: &str, path: String| {
        Case::new(
            format!("membership: remove by family {name}"),
            "DELETE",
            format!("{base}/{path}"),
        )
    };
    all.extend([
        add("res-2"),
        add("res-3"),
        add("res-4"),
        family("one", format!("{CHILD}/type-family/{member}/res-4")),
        family("again", format!("{CHILD}/type-family/{member}/res-4")),
        family("malformed", format!("{CHILD}/type-family/x/res-4")),
        family("of a malformed group", format!("x/type-family/{member}/r")),
        family("oversized", format!("{CHILD}/type-family/{member}/{long}")),
        family(
            "without credentials",
            format!("{CHILD}/type-family/{member}/r"),
        )
        .auth(Auth::None),
    ]);
}

/// Every list on both planes with the same queries. The empty names are the
/// ones that apply to a list only through `fields`.
fn list_cases(all: &mut Vec<Case>) {
    for base in ["/resource-group/v1", "/resource-group/v1/platform"] {
        for (path, fields) in [
            (
                "/groups".to_owned(),
                vec![
                    "name eq 'Child'".to_owned(),
                    "contains(name,'ibl')".to_owned(),
                    "startswith(name,'C') or endswith(name,'4')".to_owned(),
                    format!("id in ({ROOT},{CHILD})"),
                    format!("type eq '{CHILD_TYPE}' and hierarchy/parent_id eq {ROOT}"),
                    format!("tenant_id eq {TENANT_A}"),
                    "contains(id,'x')".to_owned(),
                    "tolower(name) eq 'child'".to_owned(),
                ],
            ),
            (
                format!("/groups/{ROOT}/descendants"),
                vec![
                    "hierarchy/depth eq 1".to_owned(),
                    "hierarchy/depth ge 0 and hierarchy/depth lt 1".to_owned(),
                    "hierarchy/depth eq 0 or hierarchy/depth eq 1".to_owned(),
                    format!("type eq '{CHILD_TYPE}'"),
                ],
            ),
            (
                format!("/groups/{CHILD}/ancestors"),
                vec![
                    "hierarchy/depth eq -1".to_owned(),
                    format!("type in ('{ROOT_TYPE}')"),
                ],
            ),
            (
                "/memberships".to_owned(),
                vec![
                    "resource_id eq 'res-2'".to_owned(),
                    format!("group_id eq {CHILD} and resource_type eq '{MEMBER_TYPE}'"),
                ],
            ),
        ] {
            let list = |query: &str| {
                let target = format!("{base}{path}");
                Case::get(
                    format!("list: {target} ? {query}"),
                    format!("{target}?{query}"),
                )
            };
            all.extend(
                fields
                    .iter()
                    .map(|filter| list(&format!("$filter={}", encode(filter)))),
            );
            for query in [
                "limit=1",
                "cursor={cursor}&limit=1",
                "$top=1",
                "$top=1&limit=2",
                "limit=0",
                "limit=x",
                "limit=100000",
                "cursor=x",
                "$skip=1",
                "$select=name",
                "$select=no_such_field",
                "$orderby=no_such_field",
                "$orderby=name%20desc",
                "$orderby=resource_id%20desc",
                "$orderby=",
                "$filter=",
                "$filter=name%20eq",
                "$filter=no_such_field%20eq%20'x'",
                "$filter=%ff",
                "unknown=1",
            ] {
                all.push(list(query));
            }
        }
    }
}

/// Requests outside the 17 operations.
fn routing_cases(all: &mut Vec<Case>) {
    let platform = "/resource-group/v1/platform";
    for (method, path) in [
        ("PATCH", format!("/resource-group/v1/groups/{ROOT}")),
        ("PUT", "/resource-group/v1/groups".to_owned()),
        ("GET", format!("/resource-group/v1/groups/{ROOT}/cascade")),
        ("GET", "/resource-group/v1/groups/".to_owned()),
        ("GET", "/resource-group/v1/unknown".to_owned()),
        ("POST", format!("{platform}/groups")),
        ("PUT", format!("{platform}/groups/{ROOT}")),
        ("DELETE", format!("{platform}/groups/{ROOT}")),
        ("HEAD", format!("{platform}/groups/{ROOT}")),
        ("GET", format!("{platform}/unknown")),
        // Tenant cleanup stays in process.
        ("DELETE", format!("{platform}/tenants/{TENANT_A}/groups")),
        (
            "DELETE",
            format!("/resource-group/v1/tenants/{TENANT_A}/groups"),
        ),
    ] {
        all.push(Case::new(format!("routing: {method} {path}"), method, path));
    }
}

fn delete_cases(all: &mut Vec<Case>) {
    let delete = |name: &str, path: String| {
        Case::new(
            format!("delete: {name}"),
            "DELETE",
            format!("/resource-group/v1/groups/{path}"),
        )
    };
    let recreate = |id: &str, parent: Option<&str>| {
        let kind = if parent.is_some() {
            CHILD_TYPE
        } else {
            ROOT_TYPE
        };
        Case::new(
            format!("delete: recreate {id}"),
            "POST",
            "/resource-group/v1/groups",
        )
        .json(json!({"id": id, "type": kind, "name": "Back", "parent_id": parent}))
    };
    all.extend([
        delete("a group in use", ROOT.to_owned()),
        delete("a group in use, force=false", format!("{ROOT}?force=false")),
        delete("malformed force", format!("{ROOT}?force=maybe")),
        delete("repeated force", format!("{ROOT}?force=true&force=true")),
        delete("malformed id", "x".to_owned()),
        delete("absent", ABSENT.to_owned()),
        delete("without credentials", ROOT.to_owned()).auth(Auth::None),
        delete("as another tenant", ROOT.to_owned()).auth(Auth::Bearer(BEARER_B)),
        delete("a leaf", SIBLING.to_owned()),
        delete("with force", format!("{ROOT}?force=true")),
        recreate(ROOT, None),
        recreate(CHILD, Some(ROOT)),
        delete("cascade, malformed id", "x/cascade".to_owned()),
        delete("cascade, absent", format!("{ABSENT}/cascade")),
        delete("cascade, no credentials", format!("{ROOT}/cascade")).auth(Auth::None),
        delete("cascade, another tenant", format!("{ROOT}/cascade")).auth(Auth::Bearer(BEARER_B)),
        delete("cascade", format!("{ROOT}/cascade")),
        delete("cascade again", format!("{ROOT}/cascade")),
    ]);
}

/// The responses to [`cases`], by name.
async fn exchange(addr: SocketAddr) -> BTreeMap<String, Response> {
    let mut responses = BTreeMap::new();
    let mut cursor = String::new();
    for mut case in cases() {
        case.path = case.path.replace("{cursor}", &cursor);
        let response = case.send(addr).await.unwrap();
        cursor = serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|body| Some(body["page_info"]["next_cursor"].as_str()?.to_owned()))
            .unwrap_or_default();
        let name = case.name.clone();
        assert!(
            responses.insert(case.name, response).is_none(),
            "two cases are named `{name}`"
        );
    }
    responses
}

async fn openapi(addr: SocketAddr) -> Value {
    let document = Case::get("openapi", "/openapi.json")
        .auth(Auth::None)
        .send(addr)
        .await
        .unwrap();
    assert_eq!(document.status, 200);
    serde_json::from_str(&document.body).unwrap()
}

/// The recording `name`. A missing one is an error: only [`RECORD_VAR`] writes
/// `actual` to it, and that run fails too.
fn recorded<T: Serialize + for<'de> Deserialize<'de>>(name: &str, actual: &T) -> T {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/multi_process")
        .join(name);
    if std::env::var_os(RECORD_VAR).is_some_and(|value| value == "1") {
        let text = serde_json::to_string_pretty(actual).unwrap();
        std::fs::write(&path, text + "\n").unwrap();
        panic!(
            "recorded {}: review the difference and run again without {RECORD_VAR}",
            path.display()
        );
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "no recording {}: {error}. Restore it from version control",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap()
}

#[test]
fn a_missing_recording_fails_and_is_not_written() {
    if std::env::var_os(RECORD_VAR).is_some() {
        return;
    }
    let missing = "never-recorded.json";
    let result = std::panic::catch_unwind(|| recorded(missing, &json!({})));
    result.expect_err("there is no such recording");
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/multi_process")
        .join(missing);
    assert!(!path.exists(), "{} was written", path.display());
}

#[test]
fn responses_are_equal_up_to_the_key_order_of_json() {
    let response = |status, media_type: &str, body: &str| Response {
        status,
        headers: BTreeMap::from([("content-type".to_owned(), media_type.to_owned())]),
        body: body.to_owned(),
    };
    let json = |body| response(200, "application/json", body);

    let (a, b) = (
        r#"{"a":[{"b":1,"c":null}],"d":2}"#,
        r#"{"d":2,"a":[{"c":null,"b":1}]}"#,
    );
    assert_eq!(json(a), json(b));
    assert_ne!(json(a), response(201, "application/json", b));
    assert_ne!(json(a), response(200, "application/problem+json", b));
    assert_ne!(
        response(200, "text/plain", a),
        response(200, "text/plain", b)
    );

    for (a, b) in [
        ("[1,2]", "[2,1]"),
        (r#"{"a":null}"#, "{}"),
        (r#"{"a":1}"#, r#"{"a":"1"}"#),
        // Not JSON, or empty.
        (r#"{"a":1,"b":2"#, r#"{"b":2,"a":1"#),
        ("", "null"),
    ] {
        assert_ne!(json(a), json(b));
    }
}

fn assert_responses(actual: &BTreeMap<String, Response>) {
    let expected: BTreeMap<String, Response> = recorded("http.json", actual);
    let mut differences = Vec::new();
    for (name, want) in &expected {
        match actual.get(name) {
            Some(got) if got == want => {}
            got => differences.push(format!("{name}\n  recorded: {want:?}\n  now:      {got:?}")),
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} responses changed:\n{}",
        differences.len(),
        expected.len(),
        differences.join("\n")
    );
    assert_eq!(expected.len(), actual.len(), "a case has no recording");
}

// -- Client process --

fn eq<F: FilterField>(field: &F, value: ODataValue) -> Expr {
    Expr::Compare(
        Box::new(Expr::Identifier(field.name().to_owned())),
        CompareOperator::Eq,
        Box::new(Expr::Value(value)),
    )
}

fn caller(bearer: &str, tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .bearer_token(SecretString::from(bearer.to_owned()))
        .build()
        .unwrap()
}

/// All 17 operations through the clients an SDK consumer holds.
#[allow(clippy::cognitive_complexity)] // one linear scenario; the assertions count as branches
async fn drive(api: &dyn ResourceGroupApi, reads: &dyn PlatformResourceGroupReadApi) {
    let ctx = &caller(BEARER_A, TENANT_A);
    let platform = &PlatformSecurityContext::outbound_marker();
    let all = &ODataQuery::default();

    let root = api
        .create_group(ctx, CreateGroupRequest::new(ROOT_TYPE, "O'Root & co"))
        .await
        .unwrap();
    assert_eq!(root.hierarchy.tenant_id, TENANT_A, "the bearer's tenant");
    assert_eq!((root.hierarchy.parent_id, &root.metadata), (None, &None));
    let child = api
        .create_group(
            ctx,
            CreateGroupRequest::new(CHILD_TYPE, "Child")
                .with_parent_id(Some(root.id))
                .with_metadata(Some(json!({"k": [1, null]}))),
        )
        .await
        .unwrap();
    assert_eq!(child.hierarchy.parent_id, Some(root.id));
    let child = api
        .update_group(
            ctx,
            child.id,
            UpdateGroupRequest {
                name: "Renamed".to_owned(),
                parent_id: Some(root.id),
                metadata: child.metadata,
            },
        )
        .await
        .unwrap();
    assert_eq!(child.metadata, Some(json!({"k": [1, null]})));
    let in_b = api
        .create_group(
            &caller(BEARER_B, TENANT_B),
            CreateGroupRequest::new(ROOT_TYPE, "In B"),
        )
        .await
        .unwrap();

    // Reads agree across the planes, except for the caller's scope.
    let same = |a: &dyn erased::Json, b: &dyn erased::Json| assert_eq!(a.json(), b.json());
    let named = &ODataQuery::default().with_filter(eq(
        &GroupFilterField::Name,
        ODataValue::String("O'Root & co".to_owned()),
    ));
    for listed in [
        api.list_groups(ctx, named).await.unwrap(),
        reads.list_groups(platform, named).await.unwrap(),
    ] {
        assert!(listed.items.iter().any(|g| g.id == root.id));
        assert!(listed.items.iter().all(|g| g.name == "O'Root & co"));
    }
    same(
        &api.get_group(ctx, child.id).await.unwrap(),
        &reads.get_group(platform, child.id).await.unwrap(),
    );
    not_found(api.get_group(ctx, in_b.id).await);
    same(&reads.get_group(platform, in_b.id).await.unwrap(), &in_b);
    same(
        &api.get_group_ancestors(ctx, child.id, all).await.unwrap(),
        &reads
            .get_group_ancestors(platform, child.id, all)
            .await
            .unwrap(),
    );

    // One row per page, following the cursor on either plane.
    let mut query = ODataQuery::default().with_limit(1);
    let mut depths = Vec::new();
    loop {
        let page = api.get_group_descendants(ctx, root.id, &query).await;
        let page = page.unwrap();
        same(
            &page,
            &reads
                .get_group_descendants(platform, root.id, &query)
                .await
                .unwrap(),
        );
        depths.extend(page.items.iter().map(|g| (g.id, g.hierarchy.depth)));
        assert!(depths.len() <= 2, "pagination does not end: {depths:?}");
        let Some(next) = page.page_info.next_cursor else {
            break;
        };
        query = query.with_cursor(CursorV1::decode(&next).unwrap());
    }
    assert_eq!(depths, [(root.id, 0), (child.id, 1)]);

    for resource in ["a/b \u{e4}", "res-2"] {
        let added = api
            .add_membership(ctx, child.id, MEMBER_TYPE, resource)
            .await
            .unwrap();
        assert_eq!(added.resource_id, resource);
    }
    let duplicate = api
        .add_membership(ctx, child.id, MEMBER_TYPE, "res-2")
        .await
        .unwrap_err();
    assert!(
        matches!(duplicate, CanonicalError::AlreadyExists { .. }),
        "{duplicate:?}"
    );
    let of_child = &ODataQuery::default().with_filter(eq(
        &MembershipFilterField::GroupId,
        ODataValue::Uuid(child.id),
    ));
    let members = api.list_memberships(ctx, of_child).await.unwrap();
    assert_eq!(members.items.len(), 2);
    same(
        &members,
        &reads.list_memberships(platform, of_child).await.unwrap(),
    );
    api.remove_membership(ctx, child.id, MEMBER_TYPE, "a/b \u{e4}")
        .await
        .unwrap();
    let family = gts_id!("cf.core.rg.group.v2~");
    api.remove_resource_memberships(ctx, child.id, family, "res-2")
        .await
        .unwrap();
    not_found(
        api.remove_resource_memberships(ctx, child.id, family, "res-2")
            .await,
    );

    // Invalid queries keep their category on both planes.
    let either_depth = &ODataQuery::default().with_filter(
        eq(
            &HierarchyFilterField::HierarchyDepth,
            ODataValue::Number(0i64.into()),
        )
        .or(eq(
            &HierarchyFilterField::HierarchyDepth,
            ODataValue::Number(1i64.into()),
        )),
    );
    for refused in [
        api.get_group_descendants(ctx, root.id, either_depth).await,
        reads
            .get_group_descendants(platform, root.id, either_depth)
            .await,
    ] {
        let error = refused.unwrap_err();
        assert!(
            matches!(error, CanonicalError::InvalidArgument { .. }),
            "{error:?}"
        );
    }
    unauthenticated(api.get_group(&SecurityContext::anonymous(), root.id).await);
    unauthenticated(api.get_group(&caller("wrong", TENANT_A), root.id).await);

    let refused = api.delete_group(ctx, root.id).await.unwrap_err();
    assert!(
        matches!(refused, CanonicalError::FailedPrecondition { .. }),
        "{refused:?}"
    );
    api.delete_group_cascade(ctx, root.id).await.unwrap();
    not_found(reads.get_group(platform, child.id).await);
    api.delete_group(&caller(BEARER_B, TENANT_B), in_b.id)
        .await
        .unwrap();
}

/// Compare the wire form of SDK values, which have no `PartialEq`.
mod erased {
    pub trait Json {
        fn json(&self) -> serde_json::Value;
    }

    impl<T: serde::Serialize> Json for T {
        fn json(&self) -> serde_json::Value {
            serde_json::to_value(self).unwrap()
        }
    }
}

fn not_found<T: std::fmt::Debug>(result: Result<T, CanonicalError>) {
    let error = result.unwrap_err();
    assert!(
        matches!(error, CanonicalError::NotFound { .. }),
        "{error:?}"
    );
}

fn unauthenticated<T: std::fmt::Debug>(result: Result<T, CanonicalError>) {
    let error = result.unwrap_err();
    assert!(
        matches!(error, CanonicalError::Unauthenticated { .. }),
        "{error:?}"
    );
}

/// A consumer without the provider: it knows the SDK and a base URL.
#[tokio::test]
#[ignore = "a child process of the other tests"]
async fn client_process() {
    let Ok(target) = std::env::var(TARGET_VAR) else {
        return;
    };
    let token = |token: &str| InternalTokenProvider::from_token(SecretString::from(token));
    let config = |provider| ClientConfig::new(&target).with_internal_token_provider(provider);

    // A configured internal token is not sent on the tenant plane.
    let api = ResourceGroupApiRestClient::new(config(Some(token(INTERNAL_TOKEN)))).unwrap();
    let reads =
        PlatformResourceGroupReadApiRestClient::new(config(Some(token(INTERNAL_TOKEN)))).unwrap();
    drive(&api, &reads).await;

    let platform = PlatformSecurityContext::outbound_marker();
    for provider in [None, Some(token("wrong"))] {
        let refused = PlatformResourceGroupReadApiRestClient::new(config(provider)).unwrap();
        unauthenticated(refused.list_groups(&platform, &ODataQuery::default()).await);
    }

    // The clients `#[toolkit::consumes]` wires, with a static endpoint.
    let resolver = Arc::new(StaticEndpointResolver::new(&target));
    let gear = ResourceGroup::MODULE_NAME;
    let tuning = ClientTuning::default();
    let api = ResourceGroupApiRestResolvingClient::new(resolver.clone(), gear, tuning.clone());
    let ctx = caller(BEARER_A, TENANT_A);
    api.list_groups(&ctx, &ODataQuery::default()).await.unwrap();
    let reads = PlatformResourceGroupReadApiRestResolvingClient::new(resolver, gear, tuning);
    // Its credential comes from the consumer's runtime; this process has none.
    unauthenticated(reads.list_groups(&platform, &ODataQuery::default()).await);
}

/// Run the SDK scenario of `client` against `server`.
async fn run_client(client: Release, server: &Server) {
    let vars = [(TARGET_VAR, server.url())];
    Child::spawn(client, "client_process", &vars)
        .succeeded()
        .await;
}

// -- Tests --

#[tokio::test]
async fn sdk_clients_call_every_operation_from_another_process() {
    let server = Server::start(Release::This).await;
    run_client(Release::This, &server).await;
    server.stop().await;
}

#[tokio::test]
async fn http_responses_match_the_recording() {
    let server = Server::start(Release::This).await;
    assert_responses(&exchange(server.addr).await);
    server.stop().await;
}

#[tokio::test]
async fn openapi_matches_the_recording() {
    let server = Server::start(Release::This).await;
    let document = openapi(server.addr).await;
    let expected: Value = recorded("openapi.json", &document);
    for section in ["paths", "components"] {
        let (want, got) = (&expected[section], &document[section]);
        let keys =
            |value: &Value| -> Vec<String> { value.as_object().unwrap().keys().cloned().collect() };
        assert_eq!(keys(want), keys(got), "{section}");
        for key in keys(want) {
            assert_eq!(want[&key], got[&key], "{section}/{key}");
        }
    }
    assert_eq!(expected, document);

    let operations: usize = document["paths"]
        .as_object()
        .unwrap()
        .values()
        .map(|path| path.as_object().unwrap().len())
        .sum();
    assert_eq!(operations, 17);
    server.stop().await;
}

/// Configuration may send this process's own callers to another provider. The
/// routes still answer from the local services: forwarding could loop.
#[tokio::test]
async fn inbound_requests_ignore_a_remote_client_override() {
    // Nothing listens on the discard port of a loopback address.
    let remote = json!({"transport": "rest", "endpoint": "http://127.0.0.1:9"});
    let server = Server::start_with(
        Release::This,
        json!({
            "config": {},
            "clients": {"provides": {
                "resource_group_api": remote,
                "platform_resource_group_read_api": remote,
            }},
        }),
    )
    .await;
    run_client(Release::This, &server).await;
    server.stop().await;
}

#[tokio::test]
#[ignore = "needs target/tmp/rg-mp-peer from build_multi_process_peer.sh"]
async fn interoperates_with_another_release() {
    let peer = Server::start(Release::Peer).await;
    run_client(Release::This, &peer).await;
    peer.stop().await;

    let this = Server::start(Release::This).await;
    run_client(Release::Peer, &this).await;
    this.stop().await;

    // The same requests on fresh stores, compared directly.
    let peer = Server::start(Release::Peer).await;
    let this = Server::start(Release::This).await;
    assert_eq!(exchange(peer.addr).await, exchange(this.addr).await);
    assert_eq!(openapi(peer.addr).await, openapi(this.addr).await);
    peer.stop().await;
    this.stop().await;
}

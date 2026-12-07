//! Flight-control and its configuration, behind [`super`].

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use event_broker_expense_reports_test_idp::TestIdp;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;
use toolkit_contract::runtime::config::{ClientConfig, InternalTokenProvider};
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    Entity, EntityKind, FieldSelection, GtsIdPattern, ListEntitiesRequest, ListEntitiesResponse,
    PlatformTypesRegistryApi, PlatformTypesRegistryApiRestClient,
};

use super::binaries::Binaries;
use super::process::{
    Finished, LoopbackPort, Output, POLL_BOUND, POLL_INTERVAL, START_BOUND, Spawned, poll_client,
};
use super::secrets::{PLATFORM_SECRET, json_body, redact, redact_json};

/// The stock `flight-control` on loopback, killed when dropped.
///
/// It runs with a whole configuration the harness writes into its home
/// directory. That configuration has the keys of the committed
/// `examples/event-broker-expense-reports/deploy/compose/config/flight-control.yaml` and
/// differs from it in exactly:
///
/// - `server.home_dir`: the `TempDir`;
/// - `logging`: JSON on the console only;
/// - `database.servers`: one `sqlite` server in place of `postgres`, and
///   `gears.types-registry.database`: a SQLite file in the home directory;
/// - the api-gateway's `bind_addr` and `advertise_uri` and the grpc-hub's
///   `listen_addr`: free loopback ports;
/// - the OIDC plugin's trusted issuer and its discovery URL, the `s2s_oauth`
///   discovery URL (the `TestIdp`'s issuer) and
///   `http_client.custom_ca_certificate_paths` (the bundle the `TestIdp`
///   writes).
///
/// The platform secret is not written: it is set as the two `APP__` variables
/// the committed file's header names.
///
/// It can be stopped and restarted in place ([`Self::stop`],
/// [`Self::restart`]): the same binary, configuration file, home directory,
/// ports and secret, so the registry's SQLite file in the home directory keeps
/// every document published before the stop. Every run writes into one
/// [`Output`].
pub struct FlightControl {
    // Declared first, so the running process is killed before its directory
    // goes. `None` while stopped.
    process: Mutex<Option<Spawned>>,
    // Every run's lines, in the order they arrived.
    output: Output,
    // Held to remove the home directory when the value is dropped, after the
    // last run's process is killed.
    _home: TempDir,
    binary: PathBuf,
    config_path: PathBuf,
    secret: String,
    // How many processes were started, the first run included.
    runs: AtomicUsize,
    gateway: LoopbackPort,
    directory: LoopbackPort,
}

impl std::fmt::Debug for FlightControl {
    /// Names the ports and the runs started, never the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlightControl")
            .field("gateway", &self.gateway)
            .field("directory", &self.directory)
            .field("runs", &self.runs.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl FlightControl {
    /// Starts `flight-control` against `idp` with the platform `secret`, and
    /// waits until its gateway answers `/readyz` 200.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written, or with the process's output if it
    /// exits or is not ready within the start bound.
    pub async fn start(binaries: &Binaries, idp: &TestIdp, secret: &str) -> Self {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let gateway = LoopbackPort::free();
        let directory = LoopbackPort::free();
        let config = Self::config(home.path(), idp, gateway, directory);
        let config_path = home.path().join("flight-control.yaml");
        std::fs::write(&config_path, config.to_string())
            .unwrap_or_else(|error| panic!("write {}: {error}", config_path.display()));
        let binary = binaries.flight_control();
        let command = Self::command(&binary, &config_path, secret);
        let mut process = Spawned::spawn("flight-control", command, &[secret]);
        process
            .wait_until_ready(&format!("{}/readyz", gateway.url()))
            .await;
        let output = process.output().clone();
        Self {
            process: Mutex::new(Some(process)),
            output,
            _home: home,
            binary,
            config_path,
            secret: secret.to_owned(),
            runs: AtomicUsize::new(1),
            gateway,
            directory,
        }
    }

    /// Kills the running process and waits for its exit and its last line.
    /// The home directory, and the registry file in it, stay for
    /// [`Self::restart`].
    ///
    /// # Panics
    ///
    /// Panics if flight-control is already stopped, or with its output if it
    /// does not exit within the start bound.
    pub async fn stop(&self) {
        let running = self
            .process
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(process) = running else {
            panic!("flight-control is already stopped");
        };
        process.stop().await;
    }

    /// Starts flight-control again in place, with the binary, configuration
    /// file, home directory, ports and secret of the first run, writing into
    /// the same output, and waits until its gateway answers `/readyz` 200, as
    /// [`Self::start`] does.
    ///
    /// # Panics
    ///
    /// Panics if flight-control still runs, or with the output of every run if
    /// the new process exits (for example, on a port it cannot bind) or is not
    /// ready within the start bound.
    pub async fn restart(&self) {
        assert!(
            self.process
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "flight-control still runs; stop it before a restart"
        );
        let command = Self::command(&self.binary, &self.config_path, &self.secret);
        let mut process = Spawned::spawn_into("flight-control", command, self.output.clone());
        self.runs.fetch_add(1, Ordering::Relaxed);
        process.wait_until_ready(&self.url("/readyz")).await;
        *self
            .process
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(process);
    }

    /// `flight-control --config <config_path> run` with the platform `secret`
    /// as the two `APP__` variables the committed file's header names.
    fn command(binary: &Path, config_path: &Path, secret: &str) -> Command {
        let mut command = Spawned::command(binary);
        command
            .arg("--config")
            .arg(config_path)
            .arg("run")
            .env(
                "APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET",
                secret,
            )
            .env(
                "APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET",
                secret,
            );
        command
    }

    /// Runs `flight-control --config <committed flight-control.yaml>
    /// --print-config` with no `APP__` variable and no database password set;
    /// `HOME` is a `TempDir`, so the stock `~/...` home directory the load
    /// creates lands there.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start or does not end within
    /// [`START_BOUND`].
    pub async fn print_committed_config(binaries: &Binaries) -> Finished {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let mut command = Spawned::command(&binaries.flight_control());
        command
            .arg("--config")
            .arg(Self::committed_path())
            .arg("--print-config")
            .env("HOME", home.path());
        Spawned::run_to_end("flight-control --print-config", command, &[]).await
    }

    /// The URL of `path` on the api-gateway.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.gateway.url())
    }

    /// The Directory's gRPC endpoint.
    pub fn directory_endpoint(&self) -> String {
        self.directory.url()
    }

    /// What every run wrote so far, in the order the lines arrived.
    pub fn output(&self) -> &Output {
        &self.output
    }

    /// `GET /service-discovery/v1/gears` with `token`, repeated until the
    /// element named `gear` has one instance in state `healthy`: an instance
    /// is listed `registered` until its process reports it serving, which can
    /// lag its `/readyz` 200 by one presence update. Returns the whole list,
    /// with each planted secret redacted ([`json_body`]).
    ///
    /// # Panics
    ///
    /// Panics if a request fails or its response is not 200 or not JSON, or
    /// with the last answer if the state is not reached within
    /// [`START_BOUND`].
    pub async fn gears_once_healthy(&self, token: &str, gear: &str) -> Value {
        let client = poll_client();
        let deadline = tokio::time::Instant::now() + START_BOUND;
        loop {
            let response = client
                .get(self.url("/service-discovery/v1/gears"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap_or_else(|error| panic!("list the gears: {error}"));
            assert_eq!(response.status(), reqwest::StatusCode::OK, "list the gears");
            let Some(gears) = json_body(response).await else {
                panic!("the gear list as JSON");
            };
            let healthy = gears.as_array().is_some_and(|gears| {
                gears.iter().any(|element| {
                    element["name"] == gear && element["instances"][0]["state"] == "healthy"
                })
            });
            if healthy {
                return gears;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{gear} was not healthy within {START_BOUND:?}; last answer: {gears}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// `GET /service-discovery/v1/gears` with `token`, repeated until the
    /// element named `gear` lists `instances` instances, every one `healthy`.
    /// Returns the whole list, with each planted secret redacted
    /// ([`json_body`]).
    ///
    /// # Panics
    ///
    /// Panics if a request fails or its response is not 200 or not JSON, or
    /// with the last answer if the state is not reached within
    /// [`START_BOUND`].
    pub async fn gears_once_all_healthy(&self, token: &str, gear: &str, instances: usize) -> Value {
        let client = poll_client();
        let deadline = tokio::time::Instant::now() + START_BOUND;
        loop {
            let response = client
                .get(self.url("/service-discovery/v1/gears"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap_or_else(|error| panic!("list the gears: {error}"));
            assert_eq!(response.status(), reqwest::StatusCode::OK, "list the gears");
            let Some(gears) = json_body(response).await else {
                panic!("the gear list as JSON");
            };
            let healthy = gears.as_array().is_some_and(|gears| {
                gears.iter().any(|element| {
                    element["name"] == gear
                        && element["instances"].as_array().is_some_and(|listed| {
                            listed.len() == instances
                                && listed.iter().all(|instance| instance["state"] == "healthy")
                        })
                })
            });
            if healthy {
                return gears;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{gear} had not {instances} healthy instances within {START_BOUND:?}; last \
                 answer: {gears}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Every entity of `kind` matching `pattern` in the platform registry, read
    /// with the platform secret, in one page, with every field, sorted by id,
    /// each with its planted secrets redacted ([`Self::redacted`]).
    ///
    /// # Panics
    ///
    /// Panics if `pattern` is not a pattern, the client cannot be built, the
    /// request fails (the error printed redacted, [`redact`]), or the answer
    /// does not fit one page.
    pub async fn list_entities(&self, pattern: &str, kind: EntityKind) -> Vec<Entity> {
        let registry = PlatformTypesRegistryApiRestClient::new(
            ClientConfig::new(self.url("")).with_internal_token_provider(
                InternalTokenProvider::from_token(SecretString::from(PLATFORM_SECRET.to_owned())),
            ),
        )
        .unwrap_or_else(|error| panic!("the registry client: {error}"));
        let Ok(matching) = GtsIdPattern::try_new(pattern) else {
            panic!("{pattern} is a pattern");
        };
        let request = ListEntitiesRequest::matching(matching)
            .with_kind(kind)
            .with_projection(FieldSelection::full());
        let ListEntitiesResponse { mut items, next } = registry
            .list_entities(&PlatformSecurityContext::outbound_marker(), request)
            .await
            .unwrap_or_else(|error| panic!("list {pattern}: {}", redact(&format!("{error:?}"))));
        assert_eq!(next, None, "{pattern} fits one page");
        items.sort_by(|a, b| a.gts_id.id().cmp(b.gts_id.id()));
        items.into_iter().map(Self::redacted).collect()
    }

    /// `entity` with each planted secret redacted in its four JSON fields
    /// ([`redact_json`]): the copy tests compare and print. Its other fields
    /// are typed values the SDK decoded: ids, enums, a revision, timestamps
    /// and a flag.
    fn redacted(entity: Entity) -> Entity {
        Entity {
            content: entity.content.as_ref().map(redact_json),
            resolved_schema: entity.resolved_schema.as_ref().map(redact_json),
            effective_traits: entity.effective_traits.as_ref().map(redact_json),
            effective_traits_schema: entity.effective_traits_schema.as_ref().map(redact_json),
            ..entity
        }
    }

    /// The committed file:
    /// `examples/event-broker-expense-reports/deploy/compose/config/flight-control.yaml`.
    fn committed_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../deploy/compose/config/flight-control.yaml")
    }

    /// The whole configuration (JSON is YAML); see the type's doc for how it
    /// differs from the committed file.
    fn config(home: &Path, idp: &TestIdp, gateway: LoopbackPort, directory: LoopbackPort) -> Value {
        let issuer = idp.issuer();
        let ca_bundle = idp.write_ca_bundle(home);
        let internal_auth = json!({ "provider": "shared_secret", "peer_name": "platform" });
        json!({
            "server": { "home_dir": home },
            "logging": { "default": { "console_level": "info", "console_format": "json" } },
            "database": { "servers": { "sqlite": { "engine": "sqlite" } } },
            "gears": {
                "api-gateway": { "config": {
                    "bind_addr": gateway.address(),
                    "advertise_uri": gateway.url(),
                    "auth_disabled": false,
                    "require_auth_by_default": true,
                    "internal_auth": internal_auth,
                } },
                "grpc-hub": { "config": {
                    "listen_addr": directory.address(),
                    "internal_auth": internal_auth,
                    "internal_auth_enforcement": "required",
                } },
                "service-discovery": { "config": { "trusted_registrars": ["platform"] } },
                "authn-resolver": { "config": { "vendor": "expense-reports" } },
                "oidc-authn-plugin": { "config": {
                    "vendor": "expense-reports",
                    "jwt": {
                        "clock_skew_leeway": "60s",
                        "require_audience": true,
                        "expected_audience": ["expense-reports"],
                        "trusted_issuers": [{ "issuer": issuer, "discovery_url": issuer }],
                        "claim_mapping": {
                            "subject_id": "sub",
                            "subject_tenant_id": "tenant_id",
                            "subject_type": "sub_type",
                            "token_scopes": "scope",
                        },
                    },
                    "http_client": {
                        "request_timeout": "5s",
                        "custom_ca_certificate_paths": [ca_bundle],
                    },
                    "s2s_oauth": {
                        "discovery_url": issuer,
                        "default_subject_type": "gts.fabrikam.finance.reports.worker.v1~",
                    },
                } },
                "types-registry": {
                    "database": {
                        "server": "sqlite",
                        "file": "types_registry.db",
                        "params": { "busy_timeout": "5000" },
                    },
                    "config": { "registration_policy": {
                        "gts.cf.core.events.topic.v1~fabrikam.finance.reports.*":
                            { "allowed_vendors": ["fabrikam"] },
                        "gts.cf.core.events.event.v1~fabrikam.finance.reports.*":
                            { "allowed_vendors": ["fabrikam"] },
                        "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~fabrikam.finance.*":
                            { "allowed_vendors": ["fabrikam"] },
                    } },
                },
            },
        })
    }
}

//! A topology of N executables: started in declaration order, each once the
//! previous one is ready, and torn down together.
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! use oop_harness::readiness::{self, AdmissionChecks};
//! use oop_harness::{NodeSpec, Topology, binary};
//! use serde_json::json;
//!
//! let host = binary::validated_env_path("E2E_FLIGHT_CONTROL_BINARY")?;
//! let gear = binary::validated_env_path("E2E_BINARY")?;
//! let token = "per-run-platform-secret".to_owned();
//! let host_token = token.clone();
//! let mut running = Topology::new()?
//!     // Every node's log is screened for the platform token.
//!     .secrets([token.as_str()])
//!     .node(
//!         NodeSpec::new("host", host)
//!             .config(move |_ctx, dir| Ok(json!({"server": {"home_dir": dir}})))
//!             .args(["run"])
//!             .ready(move |process, _ctx| {
//!                 let token = host_token.clone();
//!                 Box::pin(async move {
//!                     let client = readiness::http_client()?;
//!                     let checks = AdmissionChecks {
//!                         label: "host",
//!                         registry_entities: &[],
//!                         grpc_services: &[],
//!                     };
//!                     let admitted =
//!                         readiness::flight_control_admitted(process, &client, &token, &checks)
//!                             .await?;
//!                     Ok([
//!                         ("grpc".to_owned(), admitted.grpc),
//!                         ("gateway".to_owned(), admitted.gateway.to_string()),
//!                     ]
//!                     .into())
//!                 })
//!             }),
//!     )
//!     .node(
//!         NodeSpec::new("gear", gear)
//!             .env_from("TOOLKIT_DIRECTORY_ENDPOINT", |ctx| {
//!                 Ok(ctx.endpoint("host", "grpc")?.to_owned())
//!             })
//!             .config(|_ctx, dir| Ok(json!({"server": {"home_dir": dir}})))
//!             .args(["run"])
//!             .ready(|process, _ctx| {
//!                 Box::pin(async move {
//!                     process.require_owned()?;
//!                     Ok([].into())
//!                 })
//!             }),
//!     )
//!     .start()
//!     .await?;
//! running.restart("gear").await?;
//! running.shutdown()?;
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use tokio::time::timeout;

use crate::failure::render_logs;
use crate::home::Home;
use crate::poll::{CALL, STARTUP};
use crate::process::{Process, ProcessOptions, clean_command};

fn failure_log(process: &Process) -> String {
    process
        .safe_log()
        .unwrap_or_else(|error| format!("log withheld: {error}"))
}

/// Named endpoints a node published once it was ready (for example `http`).
pub type Endpoints = BTreeMap<String, String>;

type EnvFn = Box<dyn Fn(&Context) -> Result<String>>;
type ConfigFn = Box<dyn Fn(&Context, &Path) -> Result<Value>>;
type ReadyFuture<'a> = Pin<Box<dyn Future<Output = Result<Endpoints>> + 'a>>;
type ReadyFn = Box<dyn for<'a> Fn(&'a mut Process, &'a Context) -> ReadyFuture<'a>>;

/// Declaration of one process of a topology.
pub struct NodeSpec {
    name: String,
    binary: PathBuf,
    args: Vec<String>,
    env_from: Vec<(String, EnvFn)>,
    config: Option<ConfigFn>,
    ready: Option<ReadyFn>,
}

impl NodeSpec {
    /// A node named `name` running `binary` (select it with
    /// [`crate::binary`]).
    #[must_use]
    pub fn new(name: &str, binary: impl Into<PathBuf>) -> Self {
        Self {
            name: name.to_owned(),
            binary: binary.into(),
            args: Vec::new(),
            env_from: Vec::new(),
            config: None,
            ready: None,
        }
    }

    /// Arguments placed after the `--config <path>` pair.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets an environment variable computed from the endpoints of the nodes
    /// started before this one (for example `TOOLKIT_DIRECTORY_ENDPOINT`). The
    /// environment is otherwise cleared.
    #[must_use]
    pub fn env_from(
        mut self,
        key: &str,
        value: impl Fn(&Context) -> Result<String> + 'static,
    ) -> Self {
        self.env_from.push((key.to_owned(), Box::new(value)));
        self
    }

    /// Builds the node's config from the endpoints of the nodes started
    /// before it and its own directory. It is written as `<dir>/config.yaml` and
    /// passed with `--config`.
    #[must_use]
    pub fn config(mut self, build: impl Fn(&Context, &Path) -> Result<Value> + 'static) -> Self {
        self.config = Some(Box::new(build));
        self
    }

    /// Waits until the node is ready and returns the endpoints to publish to
    /// later nodes. Required. Write the closure as
    /// `|process, ctx| Box::pin(async move { ... })`; it has to notice itself
    /// that the process exited ([`Process::require_live`]).
    #[must_use]
    pub fn ready<F>(mut self, probe: F) -> Self
    where
        F: for<'a> Fn(&'a mut Process, &'a Context) -> ReadyFuture<'a> + 'static,
    {
        self.ready = Some(Box::new(probe));
        self
    }
}

/// What a node's config and probes can read about the nodes started before it.
#[derive(Debug, Default)]
pub struct Context {
    dirs: BTreeMap<String, PathBuf>,
    endpoints: BTreeMap<String, Endpoints>,
}

impl Context {
    /// The working directory of `node`.
    pub fn dir(&self, node: &str) -> Result<&Path> {
        self.dirs
            .get(node)
            .map(PathBuf::as_path)
            .with_context(|| format!("node {node} has not started"))
    }

    /// The endpoint `key` published by `node`.
    pub fn endpoint(&self, node: &str, key: &str) -> Result<&str> {
        self.endpoints
            .get(node)
            .and_then(|published| published.get(key))
            .map(String::as_str)
            .with_context(|| format!("node {node} published no endpoint {key}"))
    }
}

/// Builder of a topology.
pub struct Topology {
    home: Home,
    nodes: Vec<NodeSpec>,
    secrets: Vec<String>,
}

impl Topology {
    /// An empty topology with its own temporary home.
    pub fn new() -> Result<Self> {
        Ok(Self {
            home: Home::new()?,
            nodes: Vec::new(),
            secrets: Vec::new(),
        })
    }

    /// Values that must never appear in the output of any node of this
    /// topology (tokens, passwords). Every node screens its log against them.
    #[must_use]
    pub fn secrets<I, S>(mut self, secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.secrets.extend(secrets.into_iter().map(Into::into));
        self
    }

    /// Declares a node.
    #[must_use]
    pub fn node(mut self, spec: NodeSpec) -> Self {
        self.nodes.push(spec);
        self
    }

    /// Starts the nodes in declaration order, waiting for each to be ready.
    ///
    /// A node that fails to become ready fails the start with its captured
    /// log in the error.
    pub async fn start(self) -> Result<Running> {
        let mut running = Running {
            ctx: Context::default(),
            procs: BTreeMap::new(),
            retired: Vec::new(),
            restarts: BTreeMap::new(),
            specs: BTreeMap::new(),
            order: Vec::new(),
            secrets: self.secrets,
            home: self.home,
        };
        for spec in self.nodes {
            let name = spec.name.clone();
            let dir = running.home.create_dir(&name)?;
            running.ctx.dirs.insert(name.clone(), dir.clone());
            let config = match &spec.config {
                Some(build) => {
                    // JSON is valid YAML.
                    let path = dir.join("config.yaml");
                    std::fs::write(&path, build(&running.ctx, &dir)?.to_string())?;
                    Some(path)
                }
                None => None,
            };
            running.order.push(name.clone());
            running.specs.insert(name.clone(), (spec, config));
            if let Err(error) = running.launch(&name, &name).await {
                // The nodes started before the failing one, for the report.
                let earlier = running.logs();
                return Err(if earlier.is_empty() {
                    error
                } else {
                    error.context(format!(
                        "logs of the nodes started before {name}:\n{earlier}"
                    ))
                });
            }
        }
        Ok(running)
    }
}

/// A started topology. Dropping it stops every process.
pub struct Running {
    ctx: Context,
    procs: BTreeMap<String, Process>,
    // Processes replaced by `restart`, kept so their logs stay in the report
    // and in the secret screening.
    retired: Vec<(String, Process)>,
    restarts: BTreeMap<String, u32>,
    specs: BTreeMap<String, (NodeSpec, Option<PathBuf>)>,
    order: Vec<String>,
    secrets: Vec<String>,
    // Declared last so the processes are gone before their directory.
    home: Home,
}

#[allow(unknown_lints, de1301_no_print_macros)] // teardown errors go to the test runner's captured stderr
impl Drop for Running {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("Topology teardown failed: {error}");
        }
    }
}

impl Running {
    async fn launch(&mut self, name: &str, log_name: &str) -> Result<()> {
        let (spec, config) = self.specs.get(name).context("unknown node")?;
        let dir = self.ctx.dir(name)?.to_path_buf();
        let mut cmd: Command = clean_command(&spec.binary);
        if let Some(config) = config {
            cmd.arg("--config").arg(config);
        }
        cmd.args(&spec.args);
        for (key, value) in &spec.env_from {
            cmd.env(key, value(&self.ctx)?);
        }
        let probe = spec
            .ready
            .as_ref()
            .with_context(|| format!("node {name} declares no readiness"))?;
        let options = ProcessOptions::default().secrets(&self.secrets);
        let mut process = Process::spawn(cmd, &dir, log_name, options)?;
        // Later than STARTUP, so a probe with that deadline reports its own cause.
        let limit = STARTUP + CALL * 3;
        let ready = timeout(limit, probe(&mut process, &self.ctx)).await;
        let endpoints = match ready {
            Ok(Ok(endpoints)) => endpoints,
            Ok(Err(error)) => {
                let log = failure_log(&process);
                return Err(error.context(format!("{name} failed before ready:\n{log}")));
            }
            Err(_) => {
                let log = failure_log(&process);
                bail!("{name} not ready within {limit:?}:\n{log}");
            }
        };
        self.ctx.endpoints.insert(name.to_owned(), endpoints);
        self.procs.insert(name.to_owned(), process);
        Ok(())
    }

    /// The process of `node`.
    pub fn process(&mut self, node: &str) -> Result<&mut Process> {
        self.procs
            .get_mut(node)
            .with_context(|| format!("node {node} is not running"))
    }

    /// The endpoint `key` published by `node`.
    pub fn endpoint(&self, node: &str, key: &str) -> Result<&str> {
        self.ctx.endpoint(node, key)
    }

    /// Kills `node` and waits for it. Its log stays readable.
    pub fn stop(&mut self, node: &str) -> Result<()> {
        self.process(node)?.stop()
    }

    /// Stops `node` if needed and starts it again with the same command and
    /// config, waiting for readiness. The new log is `<node>-<n>.log`.
    ///
    /// Fails if the node publishes different endpoints than before, so a
    /// node whose address is ephemeral cannot be restarted this way; pin its
    /// address in the config.
    pub async fn restart(&mut self, node: &str) -> Result<()> {
        self.stop(node)?;
        let count = self.restarts.entry(node.to_owned()).or_default();
        *count += 1;
        let log_name = format!("{node}-{count}");
        if let Some(old) = self.procs.remove(node) {
            let label = if *count == 1 {
                node.to_owned()
            } else {
                format!("{node}-{}", *count - 1)
            };
            self.retired.push((label, old));
        }
        // Cleared first so a failed relaunch leaves no stale endpoints behind.
        let before = self.ctx.endpoints.remove(node);
        self.launch(node, &log_name).await?;
        let after = self.ctx.endpoints.get(node).cloned();
        ensure!(
            before == after,
            "restarted node {node} published different endpoints: before {before:?}, after {after:?}"
        );
        Ok(())
    }

    /// Every node's log as one failure report: the processes `restart`
    /// replaced first (oldest first, labelled `<node>` then `<node>-<n>`),
    /// then the current ones in start order.
    #[must_use]
    pub fn logs(&self) -> String {
        let current = self.order.iter().filter_map(|name| {
            self.procs.get(name).map(|process| {
                let label = match self.restarts.get(name) {
                    Some(count) => format!("{name}-{count}"),
                    None => name.clone(),
                };
                (label, process)
            })
        });
        let all: Vec<(String, &Process)> = self
            .retired
            .iter()
            .map(|(label, process)| (label.clone(), process))
            .chain(current)
            .collect();
        render_logs(
            all.iter()
                .map(|(label, process)| (label.as_str(), process.safe_log())),
        )
    }

    /// Fails when any process of the topology, a replaced one included, wrote
    /// a registered secret to its log.
    pub fn screen_logs(&self) -> Result<()> {
        for (label, process) in self
            .retired
            .iter()
            .map(|(label, process)| (label.as_str(), process))
            .chain(
                self.procs
                    .iter()
                    .map(|(name, process)| (name.as_str(), process)),
            )
        {
            process.safe_log().with_context(|| format!("{label} log"))?;
        }
        Ok(())
    }

    /// Stops every node in reverse start order.
    pub fn shutdown(&mut self) -> Result<()> {
        for name in self.order.iter().rev() {
            if let Some(process) = self.procs.get_mut(name) {
                process.stop()?;
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use serde_json::json;

    use super::{Context, Endpoints, NodeSpec, Process, ReadyFuture, Topology};

    const SERVE: &str = "while :; do sleep 0.1; done";

    fn sh(name: &str, script: &str) -> NodeSpec {
        NodeSpec::new(name, "/bin/sh").args(["-c", script])
    }

    /// A probe that waits for the child to exit and publishes its output as `out`.
    fn output<'a>(process: &'a mut Process, _: &'a Context) -> ReadyFuture<'a> {
        Box::pin(async move {
            process.exited().await?;
            Ok([("out".to_owned(), process.safe_log()?)].into())
        })
    }

    #[tokio::test]
    async fn builds_config_and_argv_and_keeps_the_log_of_a_restarted_node() {
        let mut running = Topology::new()
            .unwrap()
            // An empty secret would match every log; it must be ignored.
            .secrets([""])
            .node(sh("host", SERVE).ready(|process, _| {
                Box::pin(async move {
                    process.require_owned()?;
                    Ok([("x".to_owned(), "http://127.0.0.1:1".to_owned())].into())
                })
            }))
            .node(
                NodeSpec::new("gear", "/bin/echo")
                    .config(|ctx, _| Ok(json!({"host": ctx.endpoint("host", "x")?})))
                    .args(["run", "--x"])
                    .ready(output),
            )
            .start()
            .await
            .unwrap();
        let argv = running.endpoint("gear", "out").unwrap().trim_end();
        let path = argv
            .strip_prefix("--config ")
            .and_then(|rest| rest.strip_suffix(" run --x"))
            .unwrap_or_else(|| panic!("{argv}"));
        let config = std::fs::read_to_string(path).unwrap();
        assert!(config.contains("http://127.0.0.1:1"), "{config}");
        let before = running.process("gear").unwrap().pid();
        running.restart("gear").await.unwrap();
        assert_ne!(running.process("gear").unwrap().pid(), before);
        let report = running.logs();
        assert!(report.contains("gear log:"), "{report}");
        assert!(report.contains("gear-1 log:"), "{report}");
        running.screen_logs().unwrap();
        running.shutdown().unwrap();
    }

    #[tokio::test]
    async fn env_from_reads_published_endpoints() {
        let running = Topology::new()
            .unwrap()
            .node(sh("host", SERVE).ready(|_, _| {
                Box::pin(async {
                    Ok([("grpc".to_owned(), "http://127.0.0.1:7".to_owned())].into())
                })
            }))
            .node(
                sh("gear", r#"echo "$DIR""#)
                    .env_from("DIR", |ctx| Ok(ctx.endpoint("host", "grpc")?.to_owned()))
                    .ready(output),
            )
            .start()
            .await
            .unwrap();
        assert_eq!(
            running.endpoint("gear", "out").unwrap().trim(),
            "http://127.0.0.1:7"
        );
    }

    #[tokio::test]
    async fn a_secret_in_a_replaced_process_log_fails_the_screening() {
        // Only the first run prints the secret: it then leaves a marker file.
        let script = r#"if [ ! -e "$DIR/seen" ]; then echo hush-marker; touch "$DIR/seen"; fi"#;
        let mut running = Topology::new()
            .unwrap()
            .secrets(["hush-marker"])
            .node(
                sh("gear", script)
                    .env_from("DIR", |ctx| Ok(ctx.dir("gear")?.display().to_string()))
                    .ready(|process, _| {
                        Box::pin(async move {
                            process.exited().await?;
                            Ok(Endpoints::new())
                        })
                    }),
            )
            .start()
            .await
            .unwrap();
        running.restart("gear").await.unwrap();
        let error = running.screen_logs().unwrap_err();
        assert_eq!(error.to_string(), "gear log", "{error:#}");
        assert!(running.logs().contains("gear log withheld"));
        running.shutdown().unwrap();
    }

    #[tokio::test]
    async fn a_crashing_node_fails_start_with_its_log() {
        let error = Topology::new()
            .unwrap()
            .node(sh("bad", "echo boom-marker; exit 3").ready(|process, _| {
                Box::pin(async move {
                    process.exited().await?;
                    process.require_live()?;
                    Ok(Endpoints::new())
                })
            }))
            .start()
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("boom-marker"), "{error:#}");
    }

    #[tokio::test]
    async fn topology_wide_secrets_screen_every_node() {
        let error = Topology::new()
            .unwrap()
            .secrets(["wide-secret"])
            .node(sh("leaky", "echo wide-secret; exit 0").ready(output))
            .start()
            .await
            .err()
            .unwrap();
        let text = format!("{error:#}");
        assert!(text.contains("credential appeared"), "{text}");
        assert!(!text.contains("wide-secret"), "{text}");
    }

    #[tokio::test]
    async fn a_failed_relaunch_leaves_no_endpoints() {
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = counter.clone();
        let mut running = Topology::new()
            .unwrap()
            .node(sh("n", SERVE).ready(move |_, _| {
                let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move {
                    anyhow::ensure!(n == 0, "second start refused");
                    Ok([("x".to_owned(), "v".to_owned())].into())
                })
            }))
            .start()
            .await
            .unwrap();
        assert!(running.restart("n").await.is_err());
        assert!(running.endpoint("n", "x").is_err());
    }

    #[tokio::test]
    async fn restart_rejects_changed_endpoints_and_clears_them_on_failure() {
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = counter.clone();
        let mut running = Topology::new()
            .unwrap()
            .node(sh("n", SERVE).ready(move |_, _| {
                let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move { Ok([("x".to_owned(), format!("v{n}"))].into()) })
            }))
            .start()
            .await
            .unwrap();
        let error = running.restart("n").await.unwrap_err();
        assert!(
            format!("{error:#}").contains("different endpoints"),
            "{error:#}"
        );
    }
}

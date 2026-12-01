//! The process, its configuration and the SSE reader behind [`super`].

#![expect(
    clippy::expect_used,
    reason = "a test harness: a failed setup step fails the test with its message"
)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use event_broker_expense_reports_test_idp::TestIdp;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

/// The longest a broker takes to answer `/readyz`, or a `check` to exit.
const START_BOUND: Duration = Duration::from_secs(30);

/// The longest one `/readyz` poll waits for an answer, well inside
/// [`START_BOUND`] so a stalled poll still leaves the loop its deadline check.
const READY_POLL_BOUND: Duration = Duration::from_secs(2);

/// Proxy variables, in both spellings, removed from the broker's environment:
/// a proxy set in the developer's environment would carry the loopback `IdP`
/// traffic elsewhere.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// The lines of the committed file a local run replaces, by their text up to
/// the value. The trusted issuer's `discovery_url` is told apart from the
/// `s2s_oauth` one by its indentation.
const ISSUER_LINE: &str = "          - issuer: ";
const ISSUER_DISCOVERY_LINE: &str = "            discovery_url: ";
const CA_PATHS_LINE: &str = "        custom_ca_certificate_paths: ";

/// The configuration the broker runs with.
#[derive(Debug)]
struct BrokerConfig {
    home_dir: TempDir,
    config_path: PathBuf,
    port: u16,
    issuer: String,
}

impl BrokerConfig {
    /// A home directory and the committed configuration, pointed at `idp`.
    ///
    /// # Panics
    ///
    /// Panics if the files cannot be read or written, or if the copy differs
    /// from the committed file in anything but the three replaced lines.
    fn for_idp(idp: &TestIdp) -> Self {
        let home_dir = TempDir::new().expect("create the broker's home directory");
        let issuer = idp.issuer();
        let ca_bundle = idp.write_ca_bundle(home_dir.path());
        let committed = std::fs::read_to_string(Self::committed_path())
            .expect("read the committed broker.yaml");
        let copy = Self::pointed_at(&committed, &issuer, &ca_bundle);
        let config_path = home_dir.path().join("broker.yaml");
        std::fs::write(&config_path, copy).expect("write the broker.yaml copy");
        Self {
            home_dir,
            config_path,
            port: Self::free_port(),
            issuer,
        }
    }

    /// The committed file: `examples/event-broker-expense-reports/config/broker.yaml`.
    fn committed_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../config/broker.yaml")
    }

    /// `committed` with the issuer, its discovery URL and the CA paths of a
    /// local `IdP`, asserting no other line changed.
    fn pointed_at(committed: &str, issuer: &str, ca_bundle: &Path) -> String {
        let replaced: Vec<String> = committed
            .lines()
            .map(|line| {
                if line.starts_with(ISSUER_LINE) {
                    format!("{ISSUER_LINE}\"{issuer}\"")
                } else if line.starts_with(ISSUER_DISCOVERY_LINE) {
                    format!("{ISSUER_DISCOVERY_LINE}\"{issuer}\"")
                } else if line.starts_with(CA_PATHS_LINE) {
                    format!("{CA_PATHS_LINE}[\"{}\"]", ca_bundle.display())
                } else {
                    line.to_owned()
                }
            })
            .collect();
        let changed: Vec<&str> = committed
            .lines()
            .zip(&replaced)
            .filter(|(before, after)| before != after)
            .map(|(before, _)| before)
            .collect();
        let [issuer_line, discovery_line, ca_line] = changed.as_slice() else {
            panic!("the copy must change exactly three lines of broker.yaml, changed: {changed:?}");
        };
        assert!(issuer_line.starts_with(ISSUER_LINE), "{issuer_line}");
        assert!(
            discovery_line.starts_with(ISSUER_DISCOVERY_LINE),
            "{discovery_line}"
        );
        assert!(ca_line.starts_with(CA_PATHS_LINE), "{ca_line}");
        let mut copy = replaced.join("\n");
        copy.push('\n');
        copy
    }

    /// Binds an ephemeral port and releases it for the broker; the short
    /// window before the broker binds it is accepted, as the event broker's own
    /// server tests accept it
    /// (`gears/system/event-broker/event-broker-server/tests/common/mod.rs`).
    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .expect("bind an ephemeral port")
            .local_addr()
            .expect("the ephemeral port")
            .port()
    }

    /// The command that runs `expense-broker --config <copy> <subcommand>`
    /// with the environment overrides, killed when its handle is dropped.
    fn command(&self, subcommand: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_expense-broker"));
        command
            .arg("--config")
            .arg(&self.config_path)
            .arg(subcommand)
            .env("APP__SERVER__HOME_DIR", self.home_dir.path())
            .env(
                "APP__GEARS__API_GATEWAY__CONFIG__BIND_ADDR",
                format!("127.0.0.1:{}", self.port),
            )
            .env(
                "APP__GEARS__OIDC_AUTHN_PLUGIN__CONFIG__S2S_OAUTH__DISCOVERY_URL",
                &self.issuer,
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for variable in PROXY_VARIABLES {
            command.env_remove(variable);
        }
        command
    }
}

/// How a command that ran to its end finished.
#[derive(Debug)]
pub struct Finished {
    pub status: ExitStatus,
    /// Its stdout and stderr lines, in the order they arrived.
    pub output: String,
}

impl Finished {
    /// Runs `expense-broker --config <committed broker.yaml> check` with only
    /// its home directory set, in a [`TempDir`] removed on return.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start, or runs longer than the start bound
    /// (it is killed, and the panic shows what it wrote).
    pub async fn check_committed() -> Self {
        let home_dir = TempDir::new().expect("create the broker's home directory");
        let mut command = Command::new(env!("CARGO_BIN_EXE_expense-broker"));
        command
            .arg("--config")
            .arg(BrokerConfig::committed_path())
            .arg("check")
            .env("APP__SERVER__HOME_DIR", home_dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().expect("spawn expense-broker");
        let logs = Arc::new(Mutex::new(Vec::new()));
        let drains = [
            Broker::drain(child.stdout.take().expect("stdout is piped"), &logs),
            Broker::drain(child.stderr.take().expect("stderr is piped"), &logs),
        ];
        let status = tokio::time::timeout(START_BOUND, child.wait()).await;
        if status.is_err() {
            drop(child.kill().await);
        }
        // The pipes close when the process ends, so each drain ends with the
        // last line it wrote.
        for drain in drains {
            drain.await.expect("the output drain ends");
        }
        let output = logs.lock().expect("logs mutex").join("\n");
        let Ok(status) = status else {
            panic!("the check did not end within {START_BOUND:?}; its output:\n{output}");
        };
        Self {
            status: status.expect("wait for expense-broker"),
            output,
        }
    }
}

/// A running `expense-broker`, killed when dropped.
#[derive(Debug)]
pub struct Broker {
    child: Child,
    logs: Arc<Mutex<Vec<String>>>,
    config: BrokerConfig,
}

impl Broker {
    /// Starts the broker against `idp` and waits until `/readyz` answers 200.
    ///
    /// # Panics
    ///
    /// Panics with the broker's output if it exits, or is not ready within the
    /// start bound.
    pub async fn start(idp: &TestIdp) -> Self {
        let config = BrokerConfig::for_idp(idp);
        let mut child = config.command("run").spawn().expect("spawn expense-broker");
        let logs = Arc::new(Mutex::new(Vec::new()));
        drop(Self::drain(
            child.stdout.take().expect("stdout is piped"),
            &logs,
        ));
        drop(Self::drain(
            child.stderr.take().expect("stderr is piped"),
            &logs,
        ));
        let mut broker = Self {
            child,
            logs,
            config,
        };
        broker.wait_until_ready().await;
        broker
    }

    /// The URL of `path` on the broker.
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.config.port)
    }

    /// Every line the broker wrote to stdout and stderr so far.
    pub fn logs(&self) -> Vec<String> {
        self.logs.lock().expect("logs mutex").clone()
    }

    /// Appends each line of `reader` to `logs`; the handle ends with the
    /// reader.
    fn drain<R: AsyncRead + Unpin + Send + 'static>(
        reader: R,
        logs: &Arc<Mutex<Vec<String>>>,
    ) -> JoinHandle<()> {
        let logs = Arc::clone(logs);
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logs.lock().expect("logs mutex").push(line);
            }
        })
    }

    /// Polls `GET /readyz`, which the gateway serves outside authentication,
    /// every 100 ms until it answers 200: a separate process gives no other
    /// signal of readiness. Checks first, on every round, that this process
    /// still runs, so a listener left on the port cannot stand in for it. Each
    /// poll waits at most [`READY_POLL_BOUND`].
    async fn wait_until_ready(&mut self) {
        let client = reqwest::Client::builder()
            .timeout(READY_POLL_BOUND)
            .build()
            .expect("build the readiness client");
        let deadline = tokio::time::Instant::now() + START_BOUND;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "the broker exited ({status}) before it was ready; its output:\n{}",
                    self.logs().join("\n")
                );
            }
            if let Ok(response) = client.get(self.url("/readyz")).send().await
                && response.status().is_success()
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the broker was not ready within {START_BOUND:?}; its output:\n{}",
                self.logs().join("\n")
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Broker {
    /// Kills the broker and writes its output to the test's stderr, which the
    /// test runner shows for a failing test or under `--nocapture`.
    fn drop(&mut self) {
        eprintln!(
            "--- expense-broker output ---\n{}",
            self.logs.lock().expect("logs mutex").join("\n")
        );
        drop(self.child.start_kill());
    }
}

/// Reads SSE frames (`event: <kind>\ndata: <json>\n\n`) off a response,
/// buffering across however the socket splits them.
#[derive(Debug)]
pub struct SseFrames {
    response: reqwest::Response,
    buffer: String,
}

impl SseFrames {
    /// Sends `request` and keeps the response to read frames from. The
    /// response head arrives within `bound`; frames are bounded as they are
    /// read.
    ///
    /// # Panics
    ///
    /// Panics if the request fails or no response head arrives within `bound`.
    pub async fn open(request: reqwest::RequestBuilder, bound: Duration) -> Self {
        let response = tokio::time::timeout(bound, request.send())
            .await
            .expect("the stream opens within the bound")
            .expect("the stream request reaches the broker");
        Self {
            response,
            buffer: String::new(),
        }
    }

    /// The status of the response the stream was opened with.
    pub fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    /// The next frame's kind and data, within `bound`.
    ///
    /// # Panics
    ///
    /// Panics if no whole frame arrives within `bound`, the stream ends or
    /// breaks, or the frame is not `event:` and JSON `data:`.
    pub async fn next(&mut self, bound: Duration) -> (String, serde_json::Value) {
        tokio::time::timeout(bound, self.read_frame())
            .await
            .expect("an SSE frame arrives within the bound")
    }

    /// The next frame that is not a `heartbeat`, within `bound` for the whole
    /// wait: an idle stream interleaves heartbeats with the frames a test
    /// waits for.
    ///
    /// # Panics
    ///
    /// Panics as [`Self::next`] does, when `bound` ends before any other frame
    /// arrives.
    pub async fn next_after_heartbeats(&mut self, bound: Duration) -> (String, serde_json::Value) {
        tokio::time::timeout(bound, async {
            loop {
                let frame = self.read_frame().await;
                if frame.0 != "heartbeat" {
                    return frame;
                }
            }
        })
        .await
        .expect("a frame other than a heartbeat arrives within the bound")
    }

    /// Reads until one whole frame is buffered, without a bound of its own.
    async fn read_frame(&mut self) -> (String, serde_json::Value) {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                let (kind, data) = block
                    .trim_end()
                    .strip_prefix("event: ")
                    .and_then(|rest| rest.split_once("\ndata: "))
                    .unwrap_or_else(|| panic!("not an SSE event block: {block:?}"));
                let data = serde_json::from_str(data).expect("SSE data is JSON");
                return (kind.to_owned(), data);
            }
            let chunk = self
                .response
                .chunk()
                .await
                .expect("the SSE stream does not break")
                .expect("the SSE stream does not end before a whole frame");
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
}

/// A broker's answer to one request, its whole body read.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    /// Every `WWW-Authenticate` value, in the order the response carries them.
    pub www_authenticate: Vec<String>,
    pub body: String,
}

impl Reply {
    /// Sends `request` and reads the body, both within `bound`: a broker that
    /// stops answering fails the test instead of hanging it.
    ///
    /// # Panics
    ///
    /// Panics if the request or the body read fails, or `bound` ends first.
    pub async fn send(request: reqwest::RequestBuilder, bound: Duration) -> Self {
        tokio::time::timeout(bound, async {
            let response = request
                .send()
                .await
                .expect("the request reaches the broker");
            let status = response.status().as_u16();
            let www_authenticate = response
                .headers()
                .get_all(reqwest::header::WWW_AUTHENTICATE)
                .iter()
                .map(|value| {
                    value
                        .to_str()
                        .expect("WWW-Authenticate is visible ASCII")
                        .to_owned()
                })
                .collect();
            let body = response.text().await.expect("the body reads to its end");
            Self {
                status,
                www_authenticate,
                body,
            }
        })
        .await
        .expect("the broker answers within the bound")
    }

    /// The body as JSON.
    ///
    /// # Panics
    ///
    /// Panics if the body is not JSON.
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("the body is JSON ({error}): {:?}", self.body))
    }
}

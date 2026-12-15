//! The policy process and its configuration, behind [`super`].

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::binaries::Binaries;
use super::flight_control::FlightControl;
use super::process::{Finished, LoopbackPort, Output, Spawned};

/// The start of each line of the committed `policy.yaml` that names the
/// registry's endpoint: one under authz-resolver, one under expense-pdp.
const ENDPOINT_LINE: &str = "          endpoint: ";

/// How many lines of the committed file start with [`ENDPOINT_LINE`].
const ENDPOINT_LINES: usize = 2;

/// `expense-pdp-oop` on loopback, killed when dropped.
///
/// It runs with a copy of the committed
/// `examples/event-broker-expense-reports/deploy/compose/config/policy.yaml` in its home
/// directory, in which exactly the two `endpoint:` lines point at
/// flight-control's api-gateway (asserted each time the copy is written).
/// Through the `APP__` environment layer it gets its home directory, a free
/// loopback listen and advertise address (a loopback advertise address
/// allowed), the platform secret and JSON console logs; the Directory's
/// endpoint comes as `TOOLKIT_DIRECTORY_ENDPOINT`.
#[derive(Debug)]
pub struct Policy {
    // Declared first, so the process is killed before its directory goes.
    process: Spawned,
    home: TempDir,
    port: LoopbackPort,
}

impl Policy {
    /// Starts the policy against `flight_control` with the platform `secret`,
    /// and waits until it answers `/readyz` 200.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written or the copy changes other lines,
    /// or with the process's output if it exits or is not ready within the
    /// start bound.
    pub async fn start(binaries: &Binaries, flight_control: &FlightControl, secret: &str) -> Self {
        let mut policy = Self::spawn(binaries, flight_control, secret);
        let readyz = policy.url("/readyz");
        policy.process.wait_until_ready(&readyz).await;
        policy
    }

    /// Starts the policy against `flight_control` with the platform `secret`
    /// and waits for it to exit, polling `/readyz` meanwhile.
    ///
    /// # Panics
    ///
    /// As [`Self::start`] for the setup; with the process's output if it
    /// answers `/readyz` 200, or has not exited within the start bound.
    pub async fn run_to_exit(
        binaries: &Binaries,
        flight_control: &FlightControl,
        secret: &str,
    ) -> Finished {
        let Self {
            process,
            home,
            port,
        } = Self::spawn(binaries, flight_control, secret);
        let finished = process
            .wait_for_exit_never_ready(&format!("{}/readyz", port.url()))
            .await;
        drop(home);
        finished
    }

    /// The URL of `path` on the policy's listener.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.port.url())
    }

    /// What the process wrote so far.
    pub fn output(&self) -> &Output {
        self.process.output()
    }

    /// Waits until the process logs `message` and returns that line's
    /// `fields`.
    ///
    /// # Panics
    ///
    /// With the process's output if it exits first or does not log it within
    /// the start bound.
    pub async fn wait_for_event(&mut self, message: &str) -> serde_json::Value {
        self.process.wait_for_event(message).await
    }

    fn spawn(binaries: &Binaries, flight_control: &FlightControl, secret: &str) -> Self {
        let home = TempDir::new().unwrap_or_else(|error| panic!("create a home dir: {error}"));
        let port = LoopbackPort::free();
        let committed = std::fs::read_to_string(Self::committed_path())
            .unwrap_or_else(|error| panic!("read the committed policy.yaml: {error}"));
        let copy = Self::pointed_at(&committed, &flight_control.url(""));
        let config_path = home.path().join("policy.yaml");
        std::fs::write(&config_path, copy)
            .unwrap_or_else(|error| panic!("write {}: {error}", config_path.display()));
        let mut command = Spawned::command(&binaries.policy());
        command
            .arg("--config")
            .arg(&config_path)
            .env("APP__SERVER__HOME_DIR", home.path())
            .env("APP__OOP_HTTP__LISTEN_ADDR", port.address())
            .env("APP__OOP_HTTP__ADVERTISE_URI", port.url())
            .env("APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE", "true")
            .env("APP__OOP_HTTP__INTERNAL_AUTH__SECRET", secret)
            .env("APP__LOGGING__DEFAULT__CONSOLE_FORMAT", "json")
            .env(
                "TOOLKIT_DIRECTORY_ENDPOINT",
                flight_control.directory_endpoint(),
            );
        Self {
            process: Spawned::spawn("policy", command, &[secret]),
            home,
            port,
        }
    }

    /// The committed file:
    /// `examples/event-broker-expense-reports/deploy/compose/config/policy.yaml`.
    fn committed_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/compose/config/policy.yaml")
    }

    /// `committed` with each `endpoint:` line pointing at `registry`,
    /// asserting exactly [`ENDPOINT_LINES`] lines changed and no other.
    fn pointed_at(committed: &str, registry: &str) -> String {
        let replaced: Vec<String> = committed
            .lines()
            .map(|line| {
                if line.starts_with(ENDPOINT_LINE) {
                    format!("{ENDPOINT_LINE}\"{registry}\"")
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
        assert_eq!(
            changed.len(),
            ENDPOINT_LINES,
            "the copy must change exactly the endpoint lines of policy.yaml, changed: {changed:?}"
        );
        assert!(
            changed.iter().all(|line| line.starts_with(ENDPOINT_LINE)),
            "{changed:?}"
        );
        let mut copy = replaced.join("\n");
        copy.push('\n');
        copy
    }
}

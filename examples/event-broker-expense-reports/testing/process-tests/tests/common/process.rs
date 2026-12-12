//! A spawned process, its output and its readiness, behind [`super`].

use std::collections::hash_map::RandomState;
use std::collections::{BTreeSet, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use super::secrets::{REDACTED, json_body, redact};

/// The longest a process takes to answer `/readyz`, to log a line it is
/// expected to log, or to refuse its configuration and exit.
pub const START_BOUND: Duration = Duration::from_secs(30);

/// The longest one poll waits for an answer, well inside [`START_BOUND`] so a
/// stalled poll still leaves the loop its deadline check.
pub const POLL_BOUND: Duration = Duration::from_secs(2);

/// The pause between two polls.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The longest a process takes to exit after its SIGTERM: the reports gear's
/// 30 s stop timeout, after which the runtime aborts its task, plus 15 s for
/// the rest of the process's stop, so a process that ends only at that abort
/// still returns how it finished.
const TERMINATE_BOUND: Duration = Duration::from_secs(45);

/// The only variables a spawned process inherits; the harness sets the rest.
/// Everything else in the test's environment (proxies, secrets) stays out.
const INHERITED_VARIABLES: [&str; 5] = ["PATH", "SystemRoot", "TMPDIR", "TEMP", "TMP"];

/// The ports [`LoopbackPort::free`] picks from: below the ephemeral range of
/// Linux (32768 and up), macOS and Windows (49152 and up), so no outgoing
/// connection of a test or a process takes a picked port before its process
/// binds it.
const LISTEN_PORTS: std::ops::Range<u16> = 20_000..32_768;

/// How many random ports [`LoopbackPort::free`] tries before it gives up.
const PORT_ATTEMPTS: usize = 64;

/// The ports [`LoopbackPort::free`] has handed out in this process. The tests
/// of one test binary run in parallel in one process, and a released port
/// stays free until its process binds it, so without this record two tests
/// could pick the same port.
static HANDED_OUT: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());

/// A loopback port found free by binding it and releasing it for a process;
/// the short window before the process binds it is accepted.
#[derive(Debug, Clone, Copy)]
pub struct LoopbackPort(u16);

impl LoopbackPort {
    /// A random port of [`LISTEN_PORTS`] free at the time of the call and
    /// never handed out before in this process.
    ///
    /// # Panics
    ///
    /// Panics if none of [`PORT_ATTEMPTS`] random ports is both new and
    /// bindable.
    pub fn free() -> Self {
        let mut handed_out = HANDED_OUT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let span = u64::from(LISTEN_PORTS.end - LISTEN_PORTS.start);
        for _ in 0..PORT_ATTEMPTS {
            let random = RandomState::new().build_hasher().finish();
            let Ok(offset) = u16::try_from(random % span) else {
                continue;
            };
            let port = LISTEN_PORTS.start + offset;
            if handed_out.contains(&port) {
                continue;
            }
            if TcpListener::bind(("127.0.0.1", port)).is_ok() {
                handed_out.insert(port);
                return Self(port);
            }
        }
        panic!(
            "no free loopback port in {LISTEN_PORTS:?} after {PORT_ATTEMPTS} attempts, {} handed \
             out before",
            handed_out.len()
        );
    }

    /// `127.0.0.1:<port>`, for a listen address.
    pub fn address(self) -> String {
        format!("127.0.0.1:{}", self.0)
    }

    /// `http://127.0.0.1:<port>`, for a URL.
    pub fn url(self) -> String {
        format!("http://127.0.0.1:{}", self.0)
    }
}

/// The stdout and stderr lines of a spawned process, in the order they
/// arrived, and the secret values the harness passed to that process.
#[derive(Clone)]
pub struct Output {
    lines: Arc<Mutex<Vec<String>>>,
    secrets: Arc<[String]>,
}

impl std::fmt::Debug for Output {
    /// Counts the lines, never prints one or a secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lines = self
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        f.debug_struct("Output")
            .field("lines", &lines)
            .finish_non_exhaustive()
    }
}

impl Output {
    /// No lines yet, for a process given `secrets`.
    fn new(secrets: &[&str]) -> Self {
        Self {
            lines: Arc::default(),
            secrets: secrets.iter().map(|secret| (*secret).to_owned()).collect(),
        }
    }

    /// Starts draining the child's stdout and stderr into the lines; each
    /// handle ends when its pipe closes.
    fn drain(&self, child: &mut Child) -> [JoinHandle<()>; 2] {
        let Some(stdout) = child.stdout.take() else {
            panic!("stdout is piped");
        };
        let Some(stderr) = child.stderr.take() else {
            panic!("stderr is piped");
        };
        [self.drain_one(stdout), self.drain_one(stderr)]
    }

    fn drain_one<R: AsyncRead + Unpin + Send + 'static>(&self, reader: R) -> JoinHandle<()> {
        let lines = Arc::clone(&self.lines);
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                lines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line);
            }
        })
    }

    /// Every line so far, as the process wrote it, secrets included: only for
    /// a leak check, whose failure names line numbers and never a line. Every
    /// other reader takes [`Self::redacted_lines`], so a failing assert or
    /// message never prints a secret.
    pub fn lines_for_leak_check(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Every line so far, in order, with each secret the process was given
    /// replaced by [`REDACTED`], then each planted secret ([`redact`]): the
    /// copy asserts compare and messages print.
    pub fn redacted_lines(&self) -> Vec<String> {
        self.lines_for_leak_check()
            .into_iter()
            .map(|line| {
                redact(
                    &self
                        .secrets
                        .iter()
                        .fold(line, |line, secret| line.replace(secret.as_str(), REDACTED)),
                )
            })
            .collect()
    }

    /// [`Self::redacted_lines`] as one text, one line per text line: the copy
    /// a message prints of the whole output.
    pub fn text(&self) -> String {
        self.redacted_lines().join("\n")
    }

    /// The `fields` of the first JSON log line whose `fields.message` is
    /// `message`, read from [`Self::redacted_lines`].
    pub fn event(&self, message: &str) -> Option<Value> {
        self.redacted_lines().iter().find_map(|line| {
            let mut event: Value = serde_json::from_str(line).ok()?;
            let fields = event.get_mut("fields")?.take();
            (fields.get("message")? == message).then_some(fields)
        })
    }
}

/// The `fields` of every JSON log line whose `fields.message` is `message`,
/// in the order logged.
pub fn events(lines: &[String], message: &str) -> Vec<Value> {
    lines
        .iter()
        .filter_map(|line| {
            let mut event: Value = serde_json::from_str(line).ok()?;
            let fields = event.get_mut("fields")?.take();
            (fields["message"] == message).then_some(fields)
        })
        .collect()
}

/// Each `reconciliation finished` line the types-registry SDK logged for
/// `publisher` (the gear named in its `reconcile` span), as its 0-based
/// position and its `fields`.
pub fn publications_finished(lines: &[String], publisher: &str) -> Vec<(usize, Value)> {
    lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let mut event: Value = serde_json::from_str(line).ok()?;
            let fields = event.get_mut("fields")?.take();
            (fields["message"] == "reconciliation finished"
                && event["span"]["publisher"] == publisher)
                .then_some((index, fields))
        })
        .collect()
}

/// The static endpoint overrides a process logged, each as
/// `(owner, dep, endpoint)`.
pub fn static_overrides(lines: &[String]) -> Vec<(String, String, String)> {
    events(
        lines,
        "proxy-wiring: STATIC endpoint override in use (ADR-0004) - bypasses service discovery",
    )
    .iter()
    .map(|fields| {
        let field = |name: &str| fields[name].as_str().unwrap_or_default().to_owned();
        (field("owner"), field("dep"), field("endpoint"))
    })
    .collect()
}

/// The 0-based position of the first JSON log line whose `fields.message` is
/// `message`.
pub fn position(lines: &[String], message: &str) -> Option<usize> {
    lines.iter().position(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|event| event["fields"]["message"] == message)
    })
}

/// The error report `main` returns, from the first line of `lines` to the
/// report's end: every line from the first to the slice's end but the
/// console's JSON log lines, which the report's own lines never are, whatever
/// their indentation, and without the blank line the report's final newline
/// leaves. The console writer is asynchronous and shares the report's stderr:
/// it can interleave a JSON line between the report's lines, and the reader
/// drops it, so the block is the report exactly as the child wrote it. An
/// extra cause line is read too, so no fixed count of lines decides what the
/// caller's assert sees.
pub fn error_block(lines: &[String]) -> Vec<String> {
    let mut block: Vec<String> = lines
        .iter()
        .filter(|line| !line.starts_with('{'))
        .cloned()
        .collect();
    while block.len() > 1 && block.last().is_some_and(String::is_empty) {
        block.pop();
    }
    block
}

/// How a process that ran to its end finished.
#[derive(Debug)]
pub struct Finished {
    pub status: ExitStatus,
    /// Its stdout and stderr lines, in the order they arrived.
    pub output: Output,
    /// The names of the variables the harness set on the process, beyond
    /// [`INHERITED_VARIABLES`].
    pub variables: BTreeSet<String>,
}

/// A running process, killed when dropped.
#[derive(Debug)]
pub struct Spawned {
    child: Child,
    output: Output,
    drains: Vec<JoinHandle<()>>,
    name: &'static str,
    variables: BTreeSet<String>,
}

impl Spawned {
    /// The command for `binary`: an empty environment but for
    /// [`INHERITED_VARIABLES`], both pipes captured, killed when its handle is
    /// dropped.
    pub fn command(binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command.env_clear();
        for name in INHERITED_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Spawns `command`, named `name` in panics and in the output it writes
    /// on drop. `secrets` are the secret values `command` passes to the
    /// process; every printed copy of its output has them redacted.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start.
    pub fn spawn(name: &'static str, command: Command, secrets: &[&str]) -> Self {
        Self::spawn_into(name, command, Output::new(secrets))
    }

    /// Spawns `command` as [`Self::spawn`] does, writing its lines into
    /// `output` after the lines already there, with the secrets `output` was
    /// made for redacted from every printed copy: a process restarted in place
    /// keeps one output across its runs.
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start.
    pub fn spawn_into(name: &'static str, mut command: Command, output: Output) -> Self {
        let variables = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_some())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .filter(|name| !INHERITED_VARIABLES.contains(&name.as_str()))
            .collect();
        let mut child = command
            .spawn()
            .unwrap_or_else(|error| panic!("spawn {name}: {error}"));
        let drains = output.drain(&mut child).into();
        Self {
            child,
            output,
            drains,
            name,
            variables,
        }
    }

    /// What the process wrote so far.
    pub fn output(&self) -> &Output {
        &self.output
    }

    /// The names of the variables the harness set on the process, beyond
    /// [`INHERITED_VARIABLES`].
    pub fn variables(&self) -> &BTreeSet<String> {
        &self.variables
    }

    /// The operating system's id of the process, until it is reaped.
    ///
    /// # Panics
    ///
    /// Panics with the process's output once the process has been reaped
    /// (waited for after it exited): its id is gone then.
    pub fn pid(&self) -> u32 {
        let Some(pid) = self.child.id() else {
            panic!(
                "{} has exited; its output:\n{}",
                self.name,
                self.output.text()
            );
        };
        pid
    }

    /// Polls `url` (a `/readyz`) until it answers 200, within [`START_BOUND`]
    /// of the call ([`Self::wait_until_ready_by`]).
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits, or is not ready within
    /// [`START_BOUND`].
    pub async fn wait_until_ready(&mut self, url: &str) {
        self.wait_until_ready_by(url, tokio::time::Instant::now() + START_BOUND)
            .await;
    }

    /// Polls `url` (a probe route: `/readyz` for readiness, `/healthz` for the
    /// listener alone) until it answers 200. Checks first, on every round,
    /// that this process still runs, so a listener left on the port cannot
    /// stand in for it.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits, or if no 200 comes
    /// before `deadline`.
    pub async fn wait_until_ready_by(&mut self, url: &str, deadline: tokio::time::Instant) {
        let client = poll_client();
        loop {
            self.assert_running();
            if let Ok(response) = client.get(url).send().await
                && response.status().is_success()
            {
                return;
            }
            self.assert_before(deadline, "ready");
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Polls `url` (a `/health`) until it answers 200 with a report whose
    /// `components` hold one with this `gear` and `check`. Checks first, on
    /// every round, that this process still runs.
    ///
    /// # Panics
    ///
    /// Panics with the last answer and the process's output if it exits, or
    /// if no such answer comes before `deadline`.
    pub async fn wait_until_reported(
        &mut self,
        url: &str,
        gear: &str,
        check: &str,
        deadline: tokio::time::Instant,
    ) {
        let client = poll_client();
        loop {
            self.assert_running();
            let last = match client.get(url).send().await {
                Ok(response) => {
                    let status = response.status();
                    let body = json_body(response).await;
                    let reported = body.as_ref().is_some_and(|report| {
                        report["components"].as_array().is_some_and(|components| {
                            components.iter().any(|component| {
                                component["gear"] == gear && component["check"] == check
                            })
                        })
                    });
                    if status.is_success() && reported {
                        return;
                    }
                    match body {
                        Some(report) => format!("{status} {report}"),
                        None => format!("{status}, a body that is not JSON"),
                    }
                }
                Err(error) => format!("no answer: {error}"),
            };
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} was not ready by its deadline: no 200 report from {url} held the \
                 check {gear}/{check}; last answer: {last}; its output:\n{}",
                self.name,
                self.output.text()
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits until the process logs `message` and returns that line's
    /// `fields`, within [`START_BOUND`] of the call
    /// ([`Self::wait_for_event_by`]).
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits first, or does not log it
    /// within [`START_BOUND`].
    pub async fn wait_for_event(&mut self, message: &str) -> Value {
        self.wait_for_event_by(message, tokio::time::Instant::now() + START_BOUND)
            .await
    }

    /// Waits until the process logs `message` and returns that line's
    /// `fields`.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits first, or does not log it
    /// before `deadline`.
    pub async fn wait_for_event_by(
        &mut self,
        message: &str,
        deadline: tokio::time::Instant,
    ) -> Value {
        loop {
            if let Some(fields) = self.output.event(message) {
                return fields;
            }
            self.assert_running();
            self.assert_before(deadline, &format!("logging {message:?}"));
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits until the process has logged `message` `count` times and
    /// returns the `fields` of every line that logs it so far, in the order
    /// logged: `count` of them, or more if more came within the last poll.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exits first, or logs `message`
    /// fewer than `count` times before `deadline`.
    pub async fn wait_for_events_by(
        &mut self,
        message: &str,
        count: usize,
        deadline: tokio::time::Instant,
    ) -> Vec<Value> {
        loop {
            let logged = events(&self.output.redacted_lines(), message);
            if logged.len() >= count {
                return logged;
            }
            self.assert_running();
            self.assert_before(deadline, &format!("logging {message:?} {count} times"));
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits until `processes` have logged `message` `count` times between
    /// them and returns, per process, the `fields` of every line that logs it
    /// so far, in the order logged.
    ///
    /// # Panics
    ///
    /// Panics with a process's output if it exits first, or with each
    /// process's count and output if the count is not reached before
    /// `deadline`.
    pub async fn wait_for_events_across<const N: usize>(
        mut processes: [&mut Spawned; N],
        message: &str,
        count: usize,
        deadline: tokio::time::Instant,
    ) -> [Vec<Value>; N] {
        loop {
            let logged = processes
                .each_ref()
                .map(|process| events(&process.output.redacted_lines(), message));
            if logged.iter().map(Vec::len).sum::<usize>() >= count {
                return logged;
            }
            for process in &mut processes {
                process.assert_running();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the processes did not log {message:?} {count} times between them before \
                 their deadline;{}",
                Self::counts_and_outputs(&processes, &logged)
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Waits for the process to exit while polling `url` (a `/readyz`).
    ///
    /// # Panics
    ///
    /// Panics with the process's output if `url` answers 200 (the process
    /// went ready instead of exiting), or if it has not exited within
    /// [`START_BOUND`] (it is killed when the value drops).
    pub async fn wait_for_exit_never_ready(mut self, url: &str) -> Finished {
        let client = poll_client();
        let deadline = tokio::time::Instant::now() + START_BOUND;
        let status = loop {
            if let Some(status) = self.try_status() {
                break status;
            }
            if let Ok(response) = client.get(url).send().await
                && response.status().is_success()
            {
                panic!(
                    "{} answered /readyz 200 instead of exiting; its output:\n{}",
                    self.name,
                    self.output.text()
                );
            }
            self.assert_before(deadline, "exited");
            tokio::time::sleep(POLL_INTERVAL).await;
        };
        // The pipes close when the process ends, so each drain ends with the
        // last line it wrote.
        for drain in std::mem::take(&mut self.drains) {
            if let Err(error) = drain.await {
                panic!("the output drain of {} ended with {error}", self.name);
            }
        }
        Finished {
            status,
            output: self.output.clone(),
            variables: std::mem::take(&mut self.variables),
        }
    }

    /// Runs `command` to its end, named `name` in panics. `secrets` are the
    /// secret values `command` passes to the process, as for [`Self::spawn`].
    ///
    /// # Panics
    ///
    /// Panics if the process cannot start, or runs longer than
    /// [`START_BOUND`] (it is killed, and the panic shows what it wrote).
    pub async fn run_to_end(name: &'static str, command: Command, secrets: &[&str]) -> Finished {
        let mut spawned = Self::spawn(name, command, secrets);
        let status = tokio::time::timeout(START_BOUND, spawned.child.wait()).await;
        let Ok(status) = status else {
            panic!(
                "{name} did not end within {START_BOUND:?}; its output:\n{}",
                spawned.output.text()
            );
        };
        let status = status.unwrap_or_else(|error| panic!("wait for {name}: {error}"));
        for drain in std::mem::take(&mut spawned.drains) {
            if let Err(error) = drain.await {
                panic!("the output drain of {name} ended with {error}");
            }
        }
        Finished {
            status,
            output: spawned.output.clone(),
            variables: std::mem::take(&mut spawned.variables),
        }
    }

    /// Kills the process, waits for it to exit and for both pipes to close,
    /// and returns how it finished; its output keeps every line it wrote.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it has not exited within
    /// [`START_BOUND`] of the kill, or if an output drain fails.
    pub async fn stop(mut self) -> Finished {
        // The kill's own result is not checked: the bounded wait below
        // decides whether the process ended.
        drop(self.child.start_kill());
        let Ok(status) = tokio::time::timeout(START_BOUND, self.child.wait()).await else {
            panic!(
                "{} did not exit within {START_BOUND:?} of its kill; its output:\n{}",
                self.name,
                self.output.text()
            );
        };
        let status = status.unwrap_or_else(|error| panic!("wait for {}: {error}", self.name));
        for drain in std::mem::take(&mut self.drains) {
            if let Err(error) = drain.await {
                panic!("the output drain of {} ended with {error}", self.name);
            }
        }
        Finished {
            status,
            output: self.output.clone(),
            variables: std::mem::take(&mut self.variables),
        }
    }

    /// Sends the process SIGTERM (`kill -TERM <pid>`), waits for it to exit
    /// and for both pipes to close, and returns how it finished and the time
    /// from just before the signal to its exit; its output keeps every line it
    /// wrote.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it exited before the signal, if
    /// `kill` fails, if it has not exited within [`TERMINATE_BOUND`] of the
    /// signal (it is killed when the value drops), or if an output drain
    /// fails.
    pub async fn terminate(mut self) -> (Finished, Duration) {
        let Some(pid) = self.child.id() else {
            panic!(
                "{} exited before its SIGTERM; its output:\n{}",
                self.name,
                self.output.text()
            );
        };
        let signalled = tokio::time::Instant::now();
        let kill = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .unwrap_or_else(|error| panic!("run kill -TERM {pid} for {}: {error}", self.name));
        assert!(
            kill.success(),
            "kill -TERM {pid} for {} ended {kill}; its output:\n{}",
            self.name,
            self.output.text()
        );
        let Ok(status) = tokio::time::timeout(TERMINATE_BOUND, self.child.wait()).await else {
            panic!(
                "{} did not exit within {TERMINATE_BOUND:?} of its SIGTERM; its output:\n{}",
                self.name,
                self.output.text()
            );
        };
        let elapsed = signalled.elapsed();
        let status = status.unwrap_or_else(|error| panic!("wait for {}: {error}", self.name));
        for drain in std::mem::take(&mut self.drains) {
            if let Err(error) = drain.await {
                panic!("the output drain of {} ended with {error}", self.name);
            }
        }
        let finished = Finished {
            status,
            output: self.output.clone(),
            variables: std::mem::take(&mut self.variables),
        };
        (finished, elapsed)
    }

    /// The exit status, once the process has exited.
    fn try_status(&mut self) -> Option<ExitStatus> {
        self.child
            .try_wait()
            .unwrap_or_else(|error| panic!("poll {}: {error}", self.name))
    }

    /// Checks that the process still runs.
    ///
    /// # Panics
    ///
    /// Panics with the process's output if it has exited.
    pub fn assert_running(&mut self) {
        if let Some(status) = self.try_status() {
            panic!(
                "{} exited ({status}) early; its output:\n{}",
                self.name,
                self.output.text()
            );
        }
    }

    fn assert_before(&self, deadline: tokio::time::Instant, what: &str) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} was not {what} by its deadline; its output:\n{}",
            self.name,
            self.output.text()
        );
    }

    /// Each process by its index and name, with its count of `logged` lines
    /// (in the same order) and its output.
    fn counts_and_outputs(processes: &[&mut Spawned], logged: &[Vec<Value>]) -> String {
        processes
            .iter()
            .zip(logged)
            .enumerate()
            .map(|(index, (process, lines))| {
                format!(
                    "\nprocess {index}, {}, count {}; its output:\n{}",
                    process.name,
                    lines.len(),
                    process.output.text()
                )
            })
            .collect::<Vec<_>>()
            .concat()
    }
}

impl Drop for Spawned {
    /// Kills the process and writes its output to the test's stderr, which
    /// the test runner shows for a failing test or under `--nocapture`.
    fn drop(&mut self) {
        eprintln!("--- {} output ---\n{}", self.name, self.output.text());
        drop(self.child.start_kill());
    }
}

/// A client for the polls, each bounded by [`POLL_BOUND`].
pub fn poll_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(POLL_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the poll client: {error}"))
}

/// 1000 draws from the 12768 ports of [`LISTEN_PORTS`] repeat a port with a
/// probability above `1 - 1e-16` unless [`LoopbackPort::free`] skips the
/// ports it handed out before.
#[test]
fn loopback_ports_handed_out_in_one_run_are_distinct() {
    let ports: Vec<u16> = (0..1000).map(|_| LoopbackPort::free().0).collect();

    let distinct: HashSet<u16> = ports.iter().copied().collect();
    let mut seen = HashSet::new();
    let repeated: Vec<u16> = ports
        .iter()
        .copied()
        .filter(|port| !seen.insert(*port))
        .collect();
    assert_eq!(distinct.len(), 1000, "repeated ports: {repeated:?}");
}

/// The `/health` report [`Spawned::wait_until_reported`] waits for, as the
/// stub below answers it: one component holding the gear and check the wait
/// asks for.
const STUB_REPORT: &str = r#"{"components":[{"gear":"stub-gear","check":"stub-check"}]}"#;

/// A 200 report without that component: a 200 the wait must not return on.
const STUB_EMPTY_REPORT: &str = r#"{"components":[]}"#;

/// The deadline the case that should be reported gives the wait: the stub
/// answers within a few polls of [`POLL_INTERVAL`], so 5 s leaves room for a
/// loaded machine.
const STUB_BOUND: Duration = Duration::from_secs(5);

/// The deadline each case that should not be reported gives the wait: a
/// refused poll returns at once and a never-answered one at [`POLL_BOUND`],
/// and the wait panics at its deadline when a poll ends past it.
const STUB_UNREPORTED_BOUND: Duration = Duration::from_secs(1);

/// An HTTP/1.1 answer whose JSON body is `body`, closed after the body, so
/// no connection of the wait's client is reused across its polls.
fn stub_answer(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Answers every connection `listener` accepts with the next text `answer`
/// returns, without reading the request (a GET head is smaller than the
/// socket buffer), on a thread of its own. The thread ends once `stop` is
/// set or the listener breaks, so a case's stub is gone before the next one
/// starts.
fn stub_serve(
    listener: TcpListener,
    mut answer: impl FnMut() -> String + Send + 'static,
    stop: Arc<AtomicBool>,
) {
    // Without a nonblocking listener the thread would block on `accept` past
    // `stop`; the case's wait then runs to its deadline and fails the test.
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    if socket.write_all(answer().as_bytes()).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });
}

/// A child that stays alive for every case of the test below: the process
/// [`Spawned::wait_until_reported`] checks on each round must still run, and
/// it is killed when the case's value drops. `sleep` is in every image these
/// tests run on (the suite's runner and the dev machines are Linux).
fn stub_child() -> Spawned {
    let mut command = Spawned::command(Path::new("sleep"));
    command.arg("30");
    Spawned::spawn("sleep", command, &[])
}

/// A loopback listener for one stub, and its `http` URL: an ephemeral port,
/// below no port [`LoopbackPort`] hands out, so no process of the tests can
/// take it while a case holds the listener.
///
/// # Panics
///
/// Panics if no listener can be bound or its address not be read.
fn stub_listener() -> (TcpListener, String) {
    let listener =
        TcpListener::bind("127.0.0.1:0").unwrap_or_else(|error| panic!("bind a stub: {error}"));
    let port = listener
        .local_addr()
        .unwrap_or_else(|error| panic!("read the stub's port: {error}"))
        .port();
    (listener, format!("http://127.0.0.1:{port}/health"))
}

/// `wait_until_reported` returns only on a 200 report whose `components`
/// hold the gear and check it asks for: the stub's report ends the wait,
/// while each of the other three inputs, a 200 without that component, a
/// refused connection and a connection that nothing answers, runs the wait
/// to its deadline panic. Every stub is stopped and its listener dropped
/// before the case ends; every child is killed when the case's value drops.
#[tokio::test]
async fn wait_until_reported_returns_only_on_a_report_holding_the_gear_and_check() {
    // The stub answers the asked report at once.
    let (listener, url) = stub_listener();
    let stop = Arc::new(AtomicBool::new(false));
    stub_serve(listener, || stub_answer(STUB_REPORT), Arc::clone(&stop));
    let reported = tokio::spawn(async move {
        let mut child = stub_child();
        child
            .wait_until_reported(
                &url,
                "stub-gear",
                "stub-check",
                tokio::time::Instant::now() + STUB_BOUND,
            )
            .await;
    })
    .await;
    stop.store(true, Ordering::Relaxed);
    if let Err(error) = reported {
        panic!("the wait did not return on the asked report: {error}");
    }

    // The stub answers a report without the component first and the asked
    // one from the second request on: the wait returns, never on the first
    // answer.
    let (listener, url) = stub_listener();
    let stop = Arc::new(AtomicBool::new(false));
    let answered = std::cell::Cell::new(0_usize);
    stub_serve(
        listener,
        move || {
            let served = answered.get();
            answered.set(served + 1);
            if served == 0 {
                stub_answer(STUB_EMPTY_REPORT)
            } else {
                stub_answer(STUB_REPORT)
            }
        },
        Arc::clone(&stop),
    );
    let reported = tokio::spawn(async move {
        let mut child = stub_child();
        child
            .wait_until_reported(
                &url,
                "stub-gear",
                "stub-check",
                tokio::time::Instant::now() + STUB_BOUND,
            )
            .await;
    })
    .await;
    stop.store(true, Ordering::Relaxed);
    if let Err(error) = reported {
        panic!("the wait did not return on the asked report: {error}");
    }

    // Nothing listens: every poll is refused, and the wait runs to its
    // deadline.
    let (listener, url) = stub_listener();
    drop(listener);
    let unreported = tokio::spawn(async move {
        let mut child = stub_child();
        child
            .wait_until_reported(
                &url,
                "stub-gear",
                "stub-check",
                tokio::time::Instant::now() + STUB_UNREPORTED_BOUND,
            )
            .await;
    })
    .await;
    let Err(error) = unreported else {
        panic!("the wait returned though every poll was refused");
    };
    assert!(
        error.is_panic(),
        "the wait ended without its deadline panic: {error}"
    );

    // A listener that never accepts: the connection is answered by nothing,
    // each poll waits out its own bound, and the wait runs to its deadline.
    let (listener, url) = stub_listener();
    let unreported = tokio::spawn(async move {
        let mut child = stub_child();
        child
            .wait_until_reported(
                &url,
                "stub-gear",
                "stub-check",
                tokio::time::Instant::now() + STUB_UNREPORTED_BOUND,
            )
            .await;
    })
    .await;
    drop(listener);
    let Err(error) = unreported else {
        panic!("the wait returned though nothing answered");
    };
    assert!(
        error.is_panic(),
        "the wait ended without its deadline panic: {error}"
    );
}

/// A console JSON line interleaved between the error line and its
/// continuation lines, written there by the console's asynchronous writer, is
/// dropped by the reader: the report is read exactly as the child wrote it.
#[test]
fn an_interleaved_console_line_does_not_cut_the_error_report() {
    let lines = vec![
        "Error: GTS publication failed:".to_owned(),
        r#"{"timestamp":"2026-12-09T10:00:00.000Z","fields":{"message":"the console writer was here"}}"#.to_owned(),
        "cause one".to_owned(),
        "cause two".to_owned(),
    ];
    assert_eq!(
        error_block(&lines),
        ["Error: GTS publication failed:", "cause one", "cause two"]
    );
}

/// The outer expiry of the stalled-poll case below, well above
/// [`POLL_BOUND`] (2 s), so only the client's own bound can fire.
const STALLED_POLL_SLACK: Duration = Duration::from_secs(5);

/// A poll client ends a stalled request within its own [`POLL_BOUND`]: on a
/// stub that never answers, the send returns the client's timeout error
/// before the test's outer expiry.
#[tokio::test]
async fn a_poll_client_ends_a_stalled_request_within_its_bound() {
    let (_never_answered, url) = stub_listener();
    let sent = tokio::time::timeout(STALLED_POLL_SLACK, poll_client().get(url).send())
        .await
        .unwrap_or_else(|_| panic!("the send outlived its client's bound"));
    let Err(error) = sent else {
        panic!("the never-answering stub answered");
    };
    assert!(
        error.is_timeout(),
        "the send ended without its bound: {error}"
    );
}

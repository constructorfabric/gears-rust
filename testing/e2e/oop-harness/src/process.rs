//! Spawning and supervising one child process.
//!
//! A [`Process`] owns the child, its process group (the child leads a new
//! group on unix and [`Process::stop`] kills the whole group) and its captured
//! log. It verifies before signalling that the pid still belongs to the
//! executable it started, kills the child on drop, and [`Process::safe_log`]
//! refuses to return a log that contains a registered secret.

use std::fs::{self, File};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::time::sleep;
#[cfg(unix)]
use tokio::time::timeout;

use crate::poll::{REAP, RECHECK, STARTUP};

/// The toolkit message logged when an `OoP` process has bound its HTTP listener.
const HTTP_BOUND: &str = "OoP HTTP server bound (probes live; gear routes attach after start)";

/// Per-process settings that are not part of the command line.
pub struct ProcessOptions {
    role: String,
    secrets: Vec<String>,
}

// Hand-written so a secret can never reach a `{:?}` print.
impl std::fmt::Debug for ProcessOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessOptions")
            .field("role", &self.role)
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            role: "process".to_owned(),
            secrets: Vec::new(),
        }
    }
}

impl ProcessOptions {
    /// The role used in failure messages (`owned <role> exited before ...`).
    #[must_use]
    pub fn role(mut self, role: &str) -> Self {
        role.clone_into(&mut self.role);
        self
    }

    /// Values that must never appear in this process's output. [`Process::safe_log`]
    /// fails when the log contains one.
    #[must_use]
    pub fn secrets<I, S>(mut self, secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        // An empty secret would match every log, so it is ignored.
        self.secrets.extend(
            secrets
                .into_iter()
                .map(Into::into)
                .filter(|s: &String| !s.is_empty()),
        );
        self
    }
}

/// A `Command` with a cleared environment that keeps only what a process
/// needs to find its temp directory and shared libraries.
#[must_use]
pub fn clean_command(binary: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_clear();
    for name in ["PATH", "SystemRoot", "TMPDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd
}

/// A running (or finished) child process with a captured log.
pub struct Process {
    child: Child,
    executable: PathBuf,
    log: PathBuf,
    options: ProcessOptions,
}

#[allow(unknown_lints, de1301_no_print_macros)] // start, exit and teardown lines go to the test runner's captured output
impl Process {
    /// Starts `command` in its own process group with stdout and stderr
    /// captured to `<log_dir>/<name>.log`.
    pub fn spawn(
        mut command: Command,
        log_dir: &Path,
        name: &str,
        options: ProcessOptions,
    ) -> Result<Self> {
        let executable = fs::canonicalize(command.get_program())?;
        let log = log_dir.join(format!("{name}.log"));
        let file = File::create_new(&log)?;
        command
            .stdout(Stdio::from(file.try_clone()?))
            .stderr(Stdio::from(file));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command.spawn()?;
        println!("Started {name} pid {}", child.id());
        Ok(Self {
            child,
            executable,
            log,
            options,
        })
    }

    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    #[must_use]
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// The exit status if the child has already exited, without waiting.
    pub fn try_exit(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    /// Fails with the exit status when the child has already exited.
    pub fn require_live(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            anyhow::bail!(
                "owned {} exited before HTTP acceptance ({status})",
                self.options.role
            );
        }
        Ok(())
    }

    /// Like [`Self::require_live`], and also verifies the pid still belongs to
    /// the executable this process started.
    pub fn require_owned(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            anyhow::bail!(
                "owned {} exited before readiness ({status})",
                self.options.role
            );
        }
        self.verify_identity()
    }

    fn log(&self) -> Result<String> {
        Ok(fs::read_to_string(&self.log)?)
    }

    /// The captured output, refused when it contains a registered secret.
    pub fn safe_log(&self) -> Result<String> {
        let log = self.log()?;
        ensure!(
            self.options
                .secrets
                .iter()
                .all(|value| !log.contains(value.as_str())),
            "credential appeared in process output"
        );
        Ok(log)
    }

    /// The structured (JSON line) events of the checked log.
    pub(crate) fn log_events(&self) -> Result<Vec<Value>> {
        Ok(self
            .safe_log()?
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }

    /// The first structured event whose `fields.message` equals `message`.
    pub(crate) fn find_event(&self, message: &str) -> Result<Option<Value>> {
        Ok(self
            .log_events()?
            .into_iter()
            .find(|event| event["fields"]["message"] == message))
    }

    /// The loopback HTTP address the process logged once it bound its listener.
    pub fn bound_http(&self) -> Result<Option<SocketAddr>> {
        let Some(event) = self.find_event(HTTP_BOUND)? else {
            return Ok(None);
        };
        let addr: SocketAddr = event["fields"]["addr"]
            .as_str()
            .context("bound HTTP address")?
            .parse()?;
        ensure!(
            addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0,
            "unexpected listener"
        );
        Ok(Some(addr))
    }

    /// Waits until the child exits, bounded by [`STARTUP`].
    pub async fn exited(&mut self) -> Result<ExitStatus> {
        let started = Instant::now();
        let until = started + STARTUP;
        loop {
            if let Some(status) = self.child.try_wait()? {
                println!(
                    "Joined child {} ({status}) in {} ms",
                    self.child.id(),
                    started.elapsed().as_millis()
                );
                return Ok(status);
            }
            ensure!(
                Instant::now() < until,
                "process stayed up past the startup deadline"
            );
            sleep(RECHECK).await;
        }
    }

    /// Verifies that the pid is still our child: same process group, same
    /// executable.
    pub fn verify_identity(&self) -> Result<()> {
        #[cfg(unix)]
        let pid = self.child.id();
        #[cfg(target_os = "linux")]
        {
            let process = PathBuf::from(format!("/proc/{pid}"));
            let stat = fs::read_to_string(process.join("stat"))?;
            let (_, fields) = stat
                .rsplit_once(") ")
                .context("process status has a command")?;
            let group = fields
                .split_whitespace()
                .nth(2)
                .context("process group")?
                .parse::<u32>()?;
            let actual = fs::read_link(process.join("exe"))?;
            ensure!(
                group == pid && !actual.as_os_str().is_empty() && actual == self.executable,
                "owned process identity changed"
            );
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let output = Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "pgid=,comm="])
                .output()?;
            let output = std::str::from_utf8(&output.stdout)?.trim();
            let (group, program) = output
                .split_once(char::is_whitespace)
                .context("process identity")?;
            ensure!(
                group.parse::<u32>()? == pid
                    && !program.trim().is_empty()
                    && fs::canonicalize(program.trim())? == self.executable,
                "owned process identity changed"
            );
        }
        Ok(())
    }

    /// Sends SIGTERM to the owned child.
    #[cfg(unix)]
    pub fn terminate(&mut self) -> Result<()> {
        self.require_live()?;
        self.verify_identity()?;
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()?;
        ensure!(status.success(), "could not signal owned process");
        Ok(())
    }

    /// Asks the child to shut down and requires a clean exit within `REAP` (5 s).
    pub async fn finish(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            self.terminate()?;
            let Ok(status) = timeout(REAP, self.exited()).await else {
                if let Err(error) = self.stop() {
                    eprintln!("Child teardown failed: {error}");
                }
                anyhow::bail!("child did not exit cleanly within {REAP:?}");
            };
            let status = status?;
            ensure!(status.success(), "child failed during shutdown ({status})");
            Ok(())
        }
        #[cfg(not(unix))]
        {
            self.stop()
        }
    }

    /// Kills the child (and, on unix, its whole process group) and waits for
    /// it, bounded by `REAP` (5 s). A child that has already exited is left alone.
    ///
    /// When the identity check fails the child is still killed by handle, so
    /// it cannot be orphaned; the identity error is then returned.
    pub fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        let identity = self.verify_identity();
        let pid = self.child.id();
        let started = Instant::now();
        #[cfg(unix)]
        {
            // The child leads its own group (`process_group(0)`), so `-pid`
            // addresses the group. Best effort: the handle kill below is the
            // guarantee for the child itself.
            drop(
                Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pid}")])
                    .status(),
            );
        }
        // On Windows Child::kill uses the owned process handle.
        let killed = self.child.kill();
        let until = started + REAP;
        // Blocks the calling thread for up to REAP; acceptable in tests, where
        // `stop` runs at teardown and a SIGKILLed child exits within milliseconds.
        loop {
            if let Some(status) = self.child.try_wait()? {
                println!(
                    "Joined child {pid} ({status}) in {} ms",
                    started.elapsed().as_millis()
                );
                break;
            }
            ensure!(Instant::now() < until, "owned child did not exit");
            std::thread::sleep(RECHECK);
        }
        identity?;
        // A child that exited between the check and the kill reports an error
        // from `kill`; it is reaped now, so that is not a failure.
        drop(killed);
        Ok(())
    }
}

#[allow(unknown_lints, de1301_no_print_macros)] // teardown errors go to the test runner's captured stderr
impl Drop for Process {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            eprintln!("Child teardown failed: {e}");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::{Process, ProcessOptions, RECHECK, STARTUP};

    fn spawn(dir: &std::path::Path, script: &str) -> anyhow::Result<Process> {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        Process::spawn(cmd, dir, "p", ProcessOptions::default().secrets(["hush"]))
    }

    /// Waits until the script has installed its trap (it prints `armed`), so a
    /// signal cannot arrive before the trap does.
    async fn armed(process: &Process) -> anyhow::Result<()> {
        let until = Instant::now() + STARTUP;
        while !process.safe_log()?.contains("armed") {
            anyhow::ensure!(Instant::now() < until, "the script set no trap");
            tokio::time::sleep(RECHECK).await;
        }
        Ok(())
    }

    #[test]
    fn debug_of_options_hides_secrets() {
        let text = format!("{:?}", ProcessOptions::default().secrets(["hush"]));
        // The messages do not print `text`: a failure here means it may hold the secret.
        assert!(!text.contains("hush"), "Debug output shows a secret value");
        assert!(
            text.contains("secrets: 1"),
            "Debug output lacks the secret count"
        );
    }

    #[tokio::test]
    async fn finish_falls_back_to_kill_when_sigterm_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = spawn(
            dir.path(),
            "trap '' TERM; echo armed; while :; do sleep 0.1; done",
        )
        .unwrap();
        armed(&process).await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(30), process.finish())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            error.to_string().contains("did not exit cleanly"),
            "{error}"
        );
        assert!(process.try_exit().unwrap().is_some());
    }

    #[tokio::test]
    async fn finish_accepts_a_clean_exit_on_sigterm() {
        let dir = tempfile::tempdir().unwrap();
        let mut process = spawn(
            dir.path(),
            "trap 'exit 0' TERM; echo armed; while :; do sleep 0.1; done",
        )
        .unwrap();
        armed(&process).await.unwrap();
        process.finish().await.unwrap();
    }
}

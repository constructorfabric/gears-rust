//! Local process backend implementation

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::log_forwarder::{StreamKind, spawn_stream_forwarder};
use super::restart::{RestartDecision, RestartTracker};
use super::{BackendKind, ChildObserver, GearRuntimeBackend, InstanceHandle, OopGearConfig};
use crate::runtime::TOOLKIT_INSTANCE_ID_ENV;

/// Grace period before force-killing processes on shutdown
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// Grace period for individual instance stop
const INSTANCE_STOP_GRACE_PERIOD: Duration = Duration::from_secs(2);

/// Timeout for waiting on forwarder tasks during shutdown
const FORWARDER_DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

/// Upper bound of one [`ChildObserver::child_exited`] call, so a slow
/// directory delays a restart by at most this much.
const EXIT_REPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Send graceful termination signal to a child process.
///
/// # Returns
/// - `true` if signal was successfully sent
/// - `false` if:
///   - Process has no PID (already exited)
///   - PID cannot be converted to i32 (extremely rare: PID > 2,147,483,647)
///   - Signal delivery fails
///
/// On Unix: Sends SIGTERM which the process can handle for cleanup.
/// On Windows: Returns false since there's no reliable graceful termination
/// method for console applications.
#[cfg(unix)]
fn send_terminate_signal(child: &Child) -> bool {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let Some(pid) = child.id() else {
        return false;
    };

    let Ok(pid_i32) = i32::try_from(pid) else {
        tracing::warn!(
            pid = pid,
            "Failed to convert PID to i32, cannot send SIGTERM (PID exceeds i32::MAX: {})",
            i32::MAX
        );
        return false;
    };

    kill(Pid::from_raw(pid_i32), Signal::SIGTERM).is_ok()
}

/// Send graceful termination signal to a child process.
///
/// # Returns
/// - `false` always on Windows (no reliable graceful termination available)
///
/// On Windows there's no reliable SIGTERM equivalent for console applications.
/// We return false to indicate that graceful termination is not available,
/// and the caller should proceed with force kill.
#[cfg(windows)]
fn send_terminate_signal(_child: &Child) -> bool {
    false
}

/// Stop a child process with graceful termination and timeout.
///
/// 1. Sends SIGTERM (Unix) via `send_terminate_signal`
/// 2. Waits for process exit within `grace` period
/// 3. On timeout: force kills the process
async fn stop_child_with_grace(
    child: &mut Child,
    handle: &InstanceHandle,
    grace: Duration,
    context: &str,
) -> bool {
    let pid = child.id();
    let sent = send_terminate_signal(child);

    // Log with gear context if termination signal failed
    if !sent && pid.is_some() {
        tracing::debug!(
            gear =  %handle.gear,
            instance_id = %handle.instance_id,
            pid = ?pid,
            "{context}: graceful termination not available, will force kill"
        );
    }

    tracing::debug!(
        gear =  %handle.gear,
        instance_id = %handle.instance_id,
        pid = ?pid,
        graceful = sent,
        "{context}: sent termination signal"
    );

    match tokio::time::timeout(grace, child.wait()).await {
        Ok(Ok(status)) => {
            tracing::debug!(
                gear =  %handle.gear,
                instance_id = %handle.instance_id,
                status = ?status,
                "{context}: process exited gracefully"
            );
            true
        }
        Ok(Err(e)) => {
            tracing::warn!(
                gear =  %handle.gear,
                instance_id = %handle.instance_id,
                error = %e,
                "{context}: failed to wait for process"
            );
            false
        }
        Err(_) => {
            tracing::debug!(
                gear =  %handle.gear,
                instance_id = %handle.instance_id,
                "{context}: grace period expired, force killing"
            );
            if let Err(e) = child.kill().await {
                tracing::warn!(
                    gear =  %handle.gear,
                    instance_id = %handle.instance_id,
                    error = %e,
                    "{context}: failed to force kill"
                );
                false
            } else {
                true
            }
        }
    }
}

/// Wait for a log forwarder task to finish with timeout.
async fn wait_forwarder(
    handle: Option<JoinHandle<()>>,
    gear: &str,
    instance_id: uuid::Uuid,
    stream: &str,
) {
    let Some(h) = handle else { return };
    match tokio::time::timeout(FORWARDER_DRAIN_TIMEOUT, h).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            if e.is_panic() {
                tracing::warn!(gear, %instance_id, stream, error = %e, "log forwarder task panicked");
            } else {
                tracing::warn!(gear, %instance_id, stream, error = %e, "log forwarder task cancelled");
            }
        }
        Err(_) => {
            tracing::warn!(
                gear,
                %instance_id,
                stream,
                timeout_ms = FORWARDER_DRAIN_TIMEOUT.as_millis(),
                "log forwarder did not finish within drain timeout",
            );
        }
    }
}

/// What the backend needs to start, and restart, one child.
#[derive(Clone)]
struct SpawnSpec {
    gear: String,
    binary: PathBuf,
    args: Vec<String>,
    env: HashMap<String, String>,
    working_directory: Option<String>,
}

/// One running incarnation of a child and its log forwarders.
struct Running {
    child: Child,
    incarnation: Uuid,
    stdout_forwarder: Option<JoinHandle<()>>,
    stderr_forwarder: Option<JoinHandle<()>>,
}

impl Running {
    /// Wait, briefly, for the log forwarders to reach the end of the pipes.
    async fn drain_forwarders(&mut self, handle: &InstanceHandle) {
        wait_forwarder(
            self.stdout_forwarder.take(),
            &handle.gear,
            handle.instance_id,
            "stdout",
        )
        .await;
        wait_forwarder(
            self.stderr_forwarder.take(),
            &handle.gear,
            handle.instance_id,
            "stderr",
        )
        .await;
    }
}

/// Start one incarnation of `spec` under `instance_id`.
fn start_process(
    spec: &SpawnSpec,
    instance_id: Uuid,
    cancel: &CancellationToken,
    observer: Option<&dyn ChildObserver>,
) -> Result<Running> {
    let incarnation = Uuid::now_v7();
    let mut cmd = Command::new(&spec.binary);
    cmd.args(&spec.args);
    cmd.envs(&spec.env);
    // Set after the configured environment so it cannot be overridden: the
    // child registers under this id, and the backend deregisters it on a crash.
    cmd.env(TOOLKIT_INSTANCE_ID_ENV, instance_id.to_string());

    // A child whose handle is dropped unstopped is killed, never orphaned.
    cmd.kill_on_drop(true);

    // Pipe stdout/stderr for log forwarding
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    // Set working directory if specified
    if let Some(ref working_dir) = spec.working_directory {
        let path = Path::new(working_dir);
        if path.exists() && path.is_dir() {
            cmd.current_dir(path);
        } else {
            tracing::warn!(
                gear =  %spec.gear,
                working_dir = %working_dir,
                "Working directory does not exist or is not a directory, using current dir"
            );
        }
    }

    if observer.is_some_and(|observer| observer.child_started(instance_id, incarnation)) {
        cmd.env(
            crate::runtime::TOOLKIT_CHILD_INCARNATION_ENV,
            incarnation.to_string(),
        );
    } else {
        cmd.env_remove(crate::runtime::TOOLKIT_CHILD_INCARNATION_ENV);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(observer) = observer {
                observer.child_spawn_failed(instance_id, incarnation);
            }
            return Err(error)
                .with_context(|| format!("failed to spawn process: {}", spec.binary.display()));
        }
    };

    // Spawn log forwarder tasks for stdout/stderr with cancellation support
    let stdout_forwarder = child.stdout.take().map(|stdout| {
        spawn_stream_forwarder(
            stdout,
            spec.gear.clone(),
            instance_id,
            cancel.clone(),
            StreamKind::Stdout,
        )
    });
    let stderr_forwarder = child.stderr.take().map(|stderr| {
        spawn_stream_forwarder(
            stderr,
            spec.gear.clone(),
            instance_id,
            cancel.clone(),
            StreamKind::Stderr,
        )
    });

    Ok(Running {
        child,
        incarnation,
        stdout_forwarder,
        stderr_forwarder,
    })
}

/// A stop the backend asked for: the grace period and the log context.
type StopRequest = Option<(Duration, &'static str)>;

/// Resolve once a stop is requested. A dropped sender counts as a request.
async fn stop_requested(stop: &mut watch::Receiver<StopRequest>) -> (Duration, &'static str) {
    let request = match stop.wait_for(Option::is_some).await {
        Ok(request) => *request,
        Err(_) => None,
    };
    request.unwrap_or((INSTANCE_STOP_GRACE_PERIOD, "stop"))
}

/// Internal representation of a local process instance: its current handle
/// and the supervisor task that owns the process.
struct LocalInstance {
    /// The current incarnation: the pid changes on a restart, the id does not.
    handle: InstanceHandle,
    stop: watch::Sender<StopRequest>,
    supervisor: JoinHandle<()>,
}

impl LocalInstance {
    /// Ask the supervisor to stop the child and wait until it ended.
    async fn stop(self, grace: Duration, context: &'static str) {
        self.stop.send_replace(Some((grace, context)));
        if let Err(e) = self.supervisor.await {
            tracing::warn!(
                gear = %self.handle.gear,
                instance_id = %self.handle.instance_id,
                error = %e,
                "{context}: the supervisor of the process failed"
            );
        }
    }
}

/// Map key type for instances - uses Uuid directly
type InstanceMap = HashMap<Uuid, LocalInstance>;

/// The observer installed through [`LocalProcessBackend::set_observer`].
type SharedObserver = Arc<RwLock<Option<Arc<dyn ChildObserver>>>>;

/// Owns one child for its whole life: waits for its exit, stops it on
/// request, and restarts it per its [`RestartPolicy`](super::RestartPolicy) after an exit nobody
/// asked for. A requested stop and an exit are both observed here, so an
/// exit caused by a stop is never taken for a crash.
struct Supervisor {
    spec: SpawnSpec,
    handle: InstanceHandle,
    tracker: RestartTracker,
    stop: watch::Receiver<StopRequest>,
    instances: Arc<RwLock<InstanceMap>>,
    observer: SharedObserver,
    cancel: CancellationToken,
    dropped: CancellationToken,
}

impl Supervisor {
    async fn run(mut self, mut running: Running) {
        loop {
            let waited = tokio::select! {
                biased;
                (grace, context) = stop_requested(&mut self.stop) => {
                    let stopped = stop_child_with_grace(&mut running.child, &self.handle, grace, context).await;
                    running.drain_forwarders(&self.handle).await;
                    if stopped {
                        self.report_child(running.incarnation, true).await.ok();
                    } else {
                        self.abandon_child_scope(running.incarnation);
                    }
                    return;
                }
                waited = running.child.wait() => waited,
            };
            match waited {
                Ok(status) => tracing::warn!(
                    gear = %self.handle.gear,
                    instance_id = %self.handle.instance_id,
                    pid = ?self.handle.pid,
                    status = ?status,
                    "OoP gear process exited unexpectedly"
                ),
                Err(e) => {
                    // Not a crash: the process may still run. End it before
                    // anything else, so two processes never share the id.
                    tracing::warn!(
                        gear = %self.handle.gear,
                        instance_id = %self.handle.instance_id,
                        pid = ?self.handle.pid,
                        error = %e,
                        "failed to wait for OoP gear process; killing it"
                    );
                    if let Err(e) = running.child.kill().await {
                        tracing::error!(
                            gear = %self.handle.gear,
                            instance_id = %self.handle.instance_id,
                            pid = ?self.handle.pid,
                            error = %e,
                            "cannot confirm the OoP gear process ended; not restarting it"
                        );
                        running.drain_forwarders(&self.handle).await;
                        self.abandon_child_scope(running.incarnation);
                        self.give_up(GiveUpReason::KillFailed);
                        return;
                    }
                }
            }
            running.drain_forwarders(&self.handle).await;
            let stopping = self.stopping();
            let report = self.report_child(running.incarnation, stopping);
            if stopping {
                report.await.ok();
                return;
            }
            // Dropping the join handle stops waiting without cancelling the
            // confirmed exit's incarnation-specific cleanup.
            tokio::select! {
                biased;
                _ = stop_requested(&mut self.stop) => return,
                () = self.cancel.cancelled() => return,
                () = self.dropped.cancelled() => return,
                _ = report => {}
            }
            match self.restart().await {
                Some(next) => running = next,
                None => return,
            }
        }
    }

    /// Whether a stop was requested, the sender is gone, or the backend is
    /// shutting down: an exit now is not a crash to restart or give up.
    fn stopping(&self) -> bool {
        self.stop.borrow().is_some()
            || self.stop.has_changed().is_err()
            || self.cancel.is_cancelled()
            || self.dropped.is_cancelled()
    }

    /// Wait out the backoff and start a replacement under the same instance
    /// id. `None` when a stop or shutdown came first, or the budget is spent.
    async fn restart(&mut self) -> Option<Running> {
        loop {
            if self.stopping() {
                return None;
            }
            let (delay, attempt) = match self.tracker.on_exit(Instant::now()) {
                RestartDecision::Restart { delay, attempt } => (delay, attempt),
                RestartDecision::GiveUp { restarts } => {
                    self.give_up(GiveUpReason::BudgetSpent { restarts });
                    return None;
                }
            };
            tracing::info!(
                gear = %self.handle.gear,
                instance_id = %self.handle.instance_id,
                attempt,
                max_restarts = self.tracker.policy().max_restarts,
                delay_ms = delay.as_millis(),
                "restarting OoP gear process after backoff"
            );
            // A terminal Ctrl+C also reaches the children: they may die just
            // before the host's shutdown begins, which ends this wait.
            tokio::select! {
                biased;
                _ = stop_requested(&mut self.stop) => return None,
                () = self.cancel.cancelled() => return None,
                () = self.dropped.cancelled() => return None,
                () = tokio::time::sleep(delay) => {}
            }
            let observer = self.observer.read().clone();
            match start_process(
                &self.spec,
                self.handle.instance_id,
                &self.cancel,
                observer.as_deref(),
            ) {
                Ok(running) => {
                    self.handle.pid = running.child.id();
                    self.handle.created_at = std::time::Instant::now();
                    if let Some(instance) = self.instances.write().get_mut(&self.handle.instance_id)
                    {
                        instance.handle = self.handle.clone();
                    }
                    tracing::info!(
                        gear = %self.handle.gear,
                        instance_id = %self.handle.instance_id,
                        pid = ?self.handle.pid,
                        attempt,
                        "restarted OoP gear process"
                    );
                    // A stop that arrived meanwhile is seen first by `run`.
                    return Some(running);
                }
                Err(e) => {
                    tracing::error!(
                        gear = %self.handle.gear,
                        instance_id = %self.handle.instance_id,
                        attempt,
                        error = %format_args!("{e:#}"),
                        "failed to restart OoP gear process"
                    );
                }
            }
        }
    }

    /// Stop tracking the child and report it given up, unless a stop or
    /// shutdown came first. `stop_instance` and shutdown remove the entry
    /// before they signal the stop, and the check runs under the same lock,
    /// so a racing stop is never reported as a failure.
    fn report_child(&self, incarnation: Uuid, stopped: bool) -> JoinHandle<()> {
        spawn_exit_report(
            self.observer.read().clone(),
            self.handle.gear.clone(),
            self.handle.instance_id,
            incarnation,
            stopped,
        )
    }

    fn abandon_child_scope(&self, incarnation: Uuid) {
        if let Some(observer) = self.observer.read().as_ref() {
            observer.child_spawn_failed(self.handle.instance_id, incarnation);
        }
    }

    fn give_up(&self, reason: GiveUpReason) {
        {
            let mut instances = self.instances.write();
            if self.stopping() || instances.remove(&self.handle.instance_id).is_none() {
                return;
            }
        }
        let policy = self.tracker.policy();
        match reason {
            GiveUpReason::BudgetSpent { restarts } => tracing::error!(
                gear = %self.handle.gear,
                instance_id = %self.handle.instance_id,
                restarts,
                max_restarts = policy.max_restarts,
                window_secs = policy.window_secs,
                "OoP gear process keeps exiting; restart budget spent, the gear stays down \
                 until the host restarts"
            ),
            GiveUpReason::KillFailed => tracing::error!(
                gear = %self.handle.gear,
                instance_id = %self.handle.instance_id,
                "could not kill the OoP gear process after a wait() error; not restarting it, \
                 the gear stays down until the host restarts"
            ),
        }
        let observer = self.observer.read().clone();
        if let Some(observer) = observer {
            observer.child_given_up(&self.handle.gear, self.handle.instance_id);
        }
    }
}

/// Why a supervisor stopped running its child.
#[derive(Debug, Clone, Copy)]
enum GiveUpReason {
    /// `restarts` restarts already fell inside the window.
    BudgetSpent { restarts: u32 },
    /// `wait()` failed and the child could not be killed, so a replacement
    /// might share the instance id with a process still running.
    KillFailed,
}

/// Report a confirmed exit, with a bounded wait even if the Directory is slow.
fn spawn_exit_report(
    observer: Option<Arc<dyn ChildObserver>>,
    gear: String,
    instance_id: Uuid,
    incarnation: Uuid,
    stopped: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(observer) = observer else { return };
        let report = async {
            if stopped {
                observer
                    .child_stopped(&gear, instance_id, incarnation)
                    .await;
            } else {
                observer
                    .child_exited_with_incarnation(&gear, instance_id, incarnation)
                    .await;
            }
        };
        if tokio::time::timeout(EXIT_REPORT_TIMEOUT, report)
            .await
            .is_err()
        {
            tracing::warn!(
                gear = %gear,
                instance_id = %instance_id,
                timeout_secs = EXIT_REPORT_TIMEOUT.as_secs(),
                "reporting the exit of an OoP gear timed out"
            );
        }
    })
}

/// Backend that spawns gears as local child processes and manages their lifecycle.
///
/// Each child is owned by a supervisor task that restarts it, under the same
/// instance id, when it exits without being asked to (see
/// [`RestartPolicy`](super::RestartPolicy)),
/// and reports its exits to the [`ChildObserver`], if one is installed.
///
/// When the cancellation token is triggered, the backend will:
/// 1. Send termination signal to all processes (SIGTERM on Unix, `TerminateProcess` on Windows)
/// 2. Wait up to 5 seconds for graceful shutdown
/// 3. Force kill any remaining processes
pub struct LocalProcessBackend {
    instances: Arc<RwLock<InstanceMap>>,
    cancel: CancellationToken,
    /// Shared shutdown task: cancellation and `stop_all` await it;
    /// dropping the backend triggers it. Dropping a waiter does not stop it.
    shutdown: Arc<Shutdown>,
    /// Cancelled on drop: the watcher then stops the children, although the
    /// caller's token, which the backend only borrows, stays live.
    dropped: CancellationToken,
    observer: SharedObserver,
}

/// See [`LocalProcessBackend::shutdown`].
struct Shutdown {
    instances: Arc<RwLock<InstanceMap>>,
    /// Set under the instances lock when shutdown takes them; refuses racing spawns.
    stopping: std::sync::atomic::AtomicBool,
    started: std::sync::atomic::AtomicBool,
    done: tokio::sync::watch::Sender<bool>,
}

impl Shutdown {
    /// Start the run once, on a task of its own, and wait until it ended.
    async fn run(self: &Arc<Self>) {
        self.run_with(|shutdown| {
            Box::pin(async move { LocalProcessBackend::shutdown_all_instances(&shutdown).await })
        })
        .await;
    }

    /// [`run`](Self::run) with `body` as the run: started once, and ended for
    /// every waiter however it ends, a panic included.
    async fn run_with(
        self: &Arc<Self>,
        body: impl FnOnce(Arc<Self>) -> futures_util::future::BoxFuture<'static, ()>,
    ) {
        let mut done = self.done.subscribe();
        if !self.started.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let ended = RunEnded(Arc::clone(self));
            let run = body(Arc::clone(self));
            tokio::spawn(async move {
                let _ended = ended;
                run.await;
            });
        }
        drop(done.wait_for(|done| *done).await);
    }
}

/// Wake shutdown waiters on completion or panic.
struct RunEnded(Arc<Shutdown>);

impl Drop for RunEnded {
    fn drop(&mut self) {
        if std::thread::panicking() {
            tracing::error!(
                "LocalProcessBackend: the shutdown run panicked; children it had not stopped may still run"
            );
        }
        self.0.done.send_replace(true);
    }
}

impl Drop for LocalProcessBackend {
    fn drop(&mut self) {
        self.dropped.cancel();
    }
}

impl LocalProcessBackend {
    /// Create a new `LocalProcessBackend` with the given cancellation token.
    ///
    /// When the token is cancelled, or the backend is dropped, all spawned
    /// processes will be gracefully stopped.
    #[must_use]
    pub fn new(cancel: CancellationToken) -> Self {
        let instances = Arc::new(RwLock::new(HashMap::new()));
        let backend = Self {
            instances: Arc::clone(&instances),
            cancel: cancel.clone(),
            shutdown: Arc::new(Shutdown {
                instances,
                stopping: std::sync::atomic::AtomicBool::new(false),
                started: std::sync::atomic::AtomicBool::new(false),
                done: tokio::sync::watch::Sender::new(false),
            }),
            dropped: CancellationToken::new(),
            observer: Arc::new(RwLock::new(None)),
        };

        // Spawn background task to handle shutdown
        let shutdown = Arc::clone(&backend.shutdown);
        let dropped = backend.dropped.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {
                    tracing::info!("LocalProcessBackend: shutdown signal received, stopping all processes");
                }
                () = dropped.cancelled() => {
                    tracing::info!("LocalProcessBackend: dropped, stopping all processes");
                }
            }
            shutdown.run().await;
        });

        backend
    }

    /// Install the observer of child exits and restarts given up; it applies
    /// to children that exit from now on, including those already running.
    pub fn set_observer(&self, observer: Arc<dyn ChildObserver>) {
        *self.observer.write() = Some(observer);
    }

    /// Gracefully stop every tracked instance, with the shutdown grace
    /// period, and wait until each ended — also when the cancellation
    /// watcher began that shutdown first. Later spawns are refused.
    pub async fn stop_all(&self) {
        self.shutdown.run().await;
    }

    /// Gracefully stop all tracked instances with timeout.
    async fn shutdown_all_instances(shutdown: &Shutdown) {
        let all_instances: Vec<LocalInstance> = {
            let mut guard = shutdown.instances.write();
            shutdown
                .stopping
                .store(true, std::sync::atomic::Ordering::Release);
            guard.drain().map(|(_, inst)| inst).collect()
        };

        if all_instances.is_empty() {
            return;
        }

        tracing::info!(count = all_instances.len(), "Stopping OoP gear processes");

        // Stop all processes with grace period, concurrently: the run takes one
        // grace period, not one per child. A supervisor in its restart backoff
        // ends without restarting.
        futures_util::future::join_all(
            all_instances
                .into_iter()
                .map(|inst| inst.stop(SHUTDOWN_GRACE_PERIOD, "shutdown")),
        )
        .await;

        tracing::info!("All OoP gear processes stopped");
    }
}

#[async_trait]
impl GearRuntimeBackend for LocalProcessBackend {
    async fn spawn_instance(&self, cfg: &OopGearConfig) -> Result<InstanceHandle> {
        // Verify backend kind
        if cfg.backend != BackendKind::LocalProcess {
            bail!(
                "LocalProcessBackend can only spawn LocalProcess instances, got {:?}",
                cfg.backend
            );
        }

        // Ensure binary is set
        let binary = cfg
            .binary
            .as_ref()
            .context("executable_path must be set for LocalProcess backend")?;
        cfg.restart
            .validate()
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("invalid restart policy for {}", cfg.name))?;

        // Generate unique instance ID using UUID v7; restarts keep it.
        let instance_id = Uuid::now_v7();

        let spec = SpawnSpec {
            gear: cfg.name.clone(),
            binary: binary.clone(),
            args: cfg.args.clone(),
            env: cfg.env.clone(),
            working_directory: cfg.working_directory.clone(),
        };
        let observer = self.observer.read().clone();
        let mut running = start_process(&spec, instance_id, &self.cancel, observer.as_deref())?;
        let pid = running.child.id();

        tracing::info!(
            gear =  %cfg.name,
            instance_id = %instance_id,
            pid = ?pid,
            "Spawned OoP gear with log forwarding"
        );

        // Create handle
        let handle = InstanceHandle {
            gear: cfg.name.clone(),
            instance_id,
            backend: BackendKind::LocalProcess,
            pid,
            created_at: std::time::Instant::now(),
        };

        // Store in instances map, unless the backend is shutting down.
        {
            let mut instances = self.instances.write();
            if self
                .shutdown
                .stopping
                .load(std::sync::atomic::Ordering::Acquire)
            {
                drop(instances);
                if let Err(e) = running.child.start_kill() {
                    tracing::warn!(gear = %cfg.name, error = %e, "failed to kill a process spawned during shutdown");
                }
                if running.child.wait().await.is_ok() {
                    spawn_exit_report(
                        observer,
                        cfg.name.clone(),
                        instance_id,
                        running.incarnation,
                        true,
                    )
                    .await
                    .ok();
                } else if let Some(observer) = observer {
                    observer.child_spawn_failed(instance_id, running.incarnation);
                }
                bail!(
                    "LocalProcessBackend is shutting down; {} was not started",
                    cfg.name
                );
            }
            let (stop, stop_rx) = watch::channel(None);
            let supervisor = Supervisor {
                spec,
                handle: handle.clone(),
                tracker: RestartTracker::new(cfg.restart),
                stop: stop_rx,
                instances: Arc::clone(&self.instances),
                observer: Arc::clone(&self.observer),
                cancel: self.cancel.clone(),
                dropped: self.dropped.clone(),
            };
            instances.insert(
                instance_id,
                LocalInstance {
                    handle: handle.clone(),
                    stop,
                    supervisor: tokio::spawn(supervisor.run(running)),
                },
            );
        }

        Ok(handle)
    }

    async fn stop_instance(&self, handle: &InstanceHandle) -> Result<()> {
        let local = {
            let mut instances = self.instances.write();
            instances.remove(&handle.instance_id)
        };

        if let Some(local) = local {
            local
                .stop(INSTANCE_STOP_GRACE_PERIOD, "stop_instance")
                .await;
        } else {
            tracing::debug!(
                gear =  %handle.gear,
                instance_id = %handle.instance_id,
                "stop_instance called for unknown instance, ignoring"
            );
        }

        Ok(())
    }

    async fn list_instances(&self, gear: &str) -> Result<Vec<InstanceHandle>> {
        let instances = self.instances.read();

        let result = instances
            .values()
            .filter(|inst| inst.handle.gear == gear)
            .map(|inst| inst.handle.clone())
            .collect();

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    fn test_backend() -> LocalProcessBackend {
        LocalProcessBackend::new(CancellationToken::new())
    }

    #[tokio::test]
    async fn test_spawn_instance_requires_binary() {
        let backend = test_backend();
        let cfg = OopGearConfig::new("test_gear", BackendKind::LocalProcess);

        let result = backend.spawn_instance(&cfg).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("executable_path must be set")
        );
    }

    #[tokio::test]
    async fn test_spawn_instance_requires_correct_backend() {
        let backend = test_backend();
        let mut cfg = OopGearConfig::new("test_gear", BackendKind::K8s);
        cfg.binary = Some(PathBuf::from("/bin/echo"));

        let result = backend.spawn_instance(&cfg).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("can only spawn LocalProcess")
        );
    }

    #[tokio::test]
    async fn test_spawn_list_stop_lifecycle() {
        let backend = test_backend();

        // Create config with a valid binary that exists on most systems
        let mut cfg = OopGearConfig::new("test_gear", BackendKind::LocalProcess);

        // Use a simple command that exists cross-platform
        #[cfg(windows)]
        let binary = PathBuf::from("C:\\Windows\\System32\\cmd.exe");
        #[cfg(not(windows))]
        let binary = PathBuf::from("/bin/sleep");

        cfg.binary = Some(binary);
        cfg.args = vec!["10".to_owned()]; // sleep for 10 seconds

        // Spawn instance
        let handle = backend
            .spawn_instance(&cfg)
            .await
            .expect("should spawn instance");

        assert_eq!(handle.gear, "test_gear");
        assert!(!handle.instance_id.is_nil());
        assert_eq!(handle.backend, BackendKind::LocalProcess);

        // List instances
        let instances = backend
            .list_instances("test_gear")
            .await
            .expect("should list instances");
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].gear, "test_gear");
        assert_eq!(instances[0].instance_id, handle.instance_id);

        // Stop instance
        backend
            .stop_instance(&handle)
            .await
            .expect("should stop instance");

        // Verify it's removed
        let instances = backend
            .list_instances("test_gear")
            .await
            .expect("should list instances");
        assert_eq!(instances.len(), 0);
    }

    #[tokio::test]
    async fn test_list_instances_filters_by_gear() {
        let backend = test_backend();

        #[cfg(windows)]
        let binary = PathBuf::from("C:\\Windows\\System32\\cmd.exe");
        #[cfg(not(windows))]
        let binary = PathBuf::from("/bin/sleep");

        // Spawn instance for gear_a
        let mut cfg_a = OopGearConfig::new("gear_a", BackendKind::LocalProcess);
        cfg_a.binary = Some(binary.clone());
        cfg_a.args = vec!["10".to_owned()];

        let handle_a = backend
            .spawn_instance(&cfg_a)
            .await
            .expect("should spawn gear_a");

        // Spawn instance for gear_b
        let mut cfg_b = OopGearConfig::new("gear_b", BackendKind::LocalProcess);
        cfg_b.binary = Some(binary);
        cfg_b.args = vec!["10".to_owned()];

        let handle_b = backend
            .spawn_instance(&cfg_b)
            .await
            .expect("should spawn gear_b");

        // List gear_a instances
        let instances_a = backend
            .list_instances("gear_a")
            .await
            .expect("should list gear_a");
        assert_eq!(instances_a.len(), 1);
        assert_eq!(instances_a[0].gear, "gear_a");

        // List gear_b instances
        let instances_b = backend
            .list_instances("gear_b")
            .await
            .expect("should list gear_b");
        assert_eq!(instances_b.len(), 1);
        assert_eq!(instances_b[0].gear, "gear_b");

        // Clean up
        backend.stop_instance(&handle_a).await.ok();
        backend.stop_instance(&handle_b).await.ok();
    }

    #[tokio::test]
    async fn test_stop_nonexistent_instance() {
        let backend = test_backend();
        let handle = InstanceHandle {
            gear: "test_gear".to_owned(),
            instance_id: Uuid::new_v4(),
            backend: BackendKind::LocalProcess,
            pid: None,
            created_at: Instant::now(),
        };

        // Should not error even if instance doesn't exist
        let result = backend.stop_instance(&handle).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_list_instances_empty() {
        let backend = test_backend();
        let instances = backend
            .list_instances("nonexistent_gear")
            .await
            .expect("should list instances");
        assert_eq!(instances.len(), 0);
    }

    mod send_terminate_signal_tests {
        #[cfg(unix)]
        use {super::send_terminate_signal, std::time::Duration};

        #[cfg(unix)]
        #[tokio::test]
        async fn test_send_terminate_signal_to_valid_process() {
            // Spawn a long-running process
            let mut cmd = tokio::process::Command::new("sleep");
            cmd.args(["30"]);

            let mut child = cmd.spawn().expect("should spawn test process");

            // Send termination signal
            let result = send_terminate_signal(&child);

            // Should return true indicating signal was sent
            assert!(result, "Should successfully send SIGTERM to valid process");

            // Wait briefly for graceful shutdown
            tokio::time::timeout(Duration::from_secs(1), child.wait())
                .await
                .expect("process should exit within timeout")
                .expect("wait should succeed");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn test_send_terminate_signal_to_exited_process() {
            // Spawn a process that exits immediately using sh -c 'exit 0'
            // This works on all Unix systems (Linux, macOS, BSD)
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-c", "exit 0"]);
            let mut child = cmd.spawn().expect("should spawn test process");

            // Wait for it to exit
            tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .expect("process should exit within timeout")
                .expect("wait should succeed");

            // Try to send termination signal to exited process
            let result = send_terminate_signal(&child);

            // Should return false because PID is no longer available
            assert!(!result, "Should return false for already-exited process");
        }

        #[cfg(unix)]
        #[test]
        fn test_pid_conversion_edge_case_documentation() {
            // This test documents the edge case behavior for PIDs > i32::MAX
            // In practice, this is extremely rare as it would require:
            // 1. System uptime of weeks/months without reboot
            // 2. PID counter to wrap around multiple times
            // 3. Specific kernel configuration

            // The maximum value a u32 PID can have
            let max_u32_pid: u32 = u32::MAX;

            // This would fail to convert to i32
            let result = i32::try_from(max_u32_pid);
            assert!(result.is_err(), "u32::MAX should not fit in i32");

            // Our code handles this by logging a warning and returning false
            // preventing the dangerous unwrap_or(0) that would signal PID 0
        }

        #[cfg(unix)]
        #[test]
        fn test_pid_conversion_normal_range() {
            // Test that normal PIDs convert successfully
            let normal_pid: u32 = 12345;
            let result = i32::try_from(normal_pid);
            assert!(result.is_ok(), "Normal PID should convert to i32");
            assert_eq!(result.unwrap(), 12345);
        }
    }

    /// A process ignoring SIGTERM, for the grace-period paths, and the marker
    /// file it creates once it ignores it: see [`ignoring_sigterm`].
    #[cfg(unix)]
    fn stubborn() -> (OopGearConfig, PathBuf) {
        let marker = std::env::temp_dir().join(format!("stubborn-{}", Uuid::new_v4()));
        let mut cfg = OopGearConfig::new("stubborn", BackendKind::LocalProcess);
        cfg.binary = Some(PathBuf::from("/bin/sh"));
        // `exec`: the tracked process is the one ignoring SIGTERM, with no
        // untracked grandchild left behind by a kill. An ignored signal stays
        // ignored across `exec`.
        cfg.args = vec![
            "-c".to_owned(),
            r#"trap '' TERM; : > "$1"; exec sleep 60"#.to_owned(),
            "stubborn".to_owned(),
            marker.display().to_string(),
        ];
        (cfg, marker)
    }

    /// Wait until the stubborn child ignores SIGTERM, then remove its marker.
    #[cfg(unix)]
    async fn ignoring_sigterm(marker: &std::path::Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the stubborn child never installed its SIGTERM trap"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::remove_file(marker).ok();
    }

    #[cfg(unix)]
    fn alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }

    /// `stop_all` racing the cancellation watcher returns only once the child
    /// ended, though the watcher took the instances first.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_all_waits_for_a_shutdown_the_watcher_began() {
        let cancel = CancellationToken::new();
        let backend = LocalProcessBackend::new(cancel.clone());
        let (stubborn_cfg, marker) = stubborn();
        let handle = backend.spawn_instance(&stubborn_cfg).await.expect("spawn");
        let pid = handle.pid.expect("a pid");
        ignoring_sigterm(&marker).await;

        cancel.cancel();
        while backend.instances.read().contains_key(&handle.instance_id) {
            tokio::task::yield_now().await;
        }
        backend.stop_all().await;

        assert!(!alive(pid), "the child ended before stop_all returned");
        assert!(
            backend.spawn_instance(&stubborn().0).await.is_err(),
            "no spawn after shutdown"
        );
    }

    /// Dropping the backend stops its children though the caller's token,
    /// which it only borrows, stays live.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_backend_stops_its_children() {
        let cancel = CancellationToken::new();
        let backend = LocalProcessBackend::new(cancel.clone());
        let mut cfg = OopGearConfig::new("sleeper", BackendKind::LocalProcess);
        cfg.binary = Some(PathBuf::from("/bin/sleep"));
        cfg.args = vec!["60".to_owned()];
        let pid = backend
            .spawn_instance(&cfg)
            .await
            .expect("spawn")
            .pid
            .expect("a pid");

        drop(backend);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while alive(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the child outlived the backend"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!cancel.is_cancelled());
    }

    /// A `stop_all` abandoned mid-run — its future dropped while the stubborn
    /// child sits in its grace period — and then the backend dropped: the run
    /// belongs to its own task, so the child still ends.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_stop_all_still_stops_the_child() {
        let cancel = CancellationToken::new();
        let backend = LocalProcessBackend::new(cancel.clone());
        let (stubborn_cfg, marker) = stubborn();
        let handle = backend.spawn_instance(&stubborn_cfg).await.expect("spawn");
        let pid = handle.pid.expect("a pid");
        ignoring_sigterm(&marker).await;

        let stopping = tokio::time::timeout(Duration::from_millis(200), backend.stop_all()).await;
        assert!(
            stopping.is_err(),
            "abandoned while the child ignores SIGTERM"
        );
        assert!(
            backend.instances.read().is_empty(),
            "the run took the instances"
        );
        drop(backend);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while alive(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the child outlived the abandoned stop"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!cancel.is_cancelled());
    }
    /// Records what a backend reports to its observer.
    #[cfg(unix)]
    #[derive(Default)]
    struct Recorder {
        stopped: parking_lot::Mutex<Vec<(String, Uuid, Uuid)>>,
        exited: parking_lot::Mutex<Vec<(String, Uuid)>>,
        given_up: parking_lot::Mutex<Vec<(String, Uuid)>>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl ChildObserver for Recorder {
        async fn child_exited(&self, gear: &str, instance_id: Uuid) {
            self.exited.lock().push((gear.to_owned(), instance_id));
        }

        async fn child_stopped(&self, gear: &str, instance_id: Uuid, incarnation: Uuid) {
            self.stopped
                .lock()
                .push((gear.to_owned(), instance_id, incarnation));
        }

        fn child_given_up(&self, gear: &str, instance_id: Uuid) {
            self.given_up.lock().push((gear.to_owned(), instance_id));
        }
    }

    #[cfg(unix)]
    fn observed_backend(cancel: CancellationToken) -> (LocalProcessBackend, Arc<Recorder>) {
        let backend = LocalProcessBackend::new(cancel);
        let recorder = Arc::new(Recorder::default());
        backend.set_observer(Arc::clone(&recorder) as Arc<dyn ChildObserver>);
        (backend, recorder)
    }

    /// Restarts within a minute, after a few milliseconds.
    fn fast_restarts(max_restarts: u32) -> super::super::RestartPolicy {
        super::super::RestartPolicy {
            max_restarts,
            window_secs: 60,
            initial_backoff_ms: 20,
            max_backoff_ms: 100,
        }
    }

    /// A fresh directory for the markers a test child writes.
    #[cfg(unix)]
    fn marker_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("local-backend-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("marker dir");
        dir
    }

    /// A `/bin/sh` child running `script` with `$1` set to `arg`.
    #[cfg(unix)]
    fn sh(gear: &str, script: &str, arg: &std::path::Path) -> OopGearConfig {
        let mut cfg = OopGearConfig::new(gear, BackendKind::LocalProcess);
        cfg.binary = Some(PathBuf::from("/bin/sh"));
        cfg.args = vec![
            "-c".to_owned(),
            script.to_owned(),
            gear.to_owned(),
            arg.display().to_string(),
        ];
        cfg
    }

    /// Poll `condition` every 10 ms for up to 10 s.
    #[cfg(unix)]
    async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The complete first line of `path`, once the child has written it.
    #[cfg(unix)]
    async fn marker_line(path: &std::path::Path) -> String {
        let mut line = None;
        eventually(&format!("{} to be written", path.display()), || {
            line = std::fs::read_to_string(path)
                .ok()
                .filter(|text| text.ends_with('\n'))
                .map(|text| text.trim().to_owned());
            line.is_some()
        })
        .await;
        line.unwrap_or_default()
    }

    /// A child killed from outside comes back as a new process under the
    /// same instance id, which it receives in `TOOLKIT_INSTANCE_ID` (over a
    /// configured value), after the observer heard of the death; the
    /// original handle still stops it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_killed_child_is_restarted_under_its_instance_id() {
        let (backend, recorder) = observed_backend(CancellationToken::new());
        let dir = marker_dir();
        // Each incarnation writes its id to a file named by its pid: the
        // "ready" signal of this stand-in for a gear process.
        let mut cfg = sh(
            "phoenix",
            r#"echo "$TOOLKIT_INSTANCE_ID" > "$1/$$"; exec sleep 60"#,
            &dir,
        );
        cfg.env
            .insert(TOOLKIT_INSTANCE_ID_ENV.to_owned(), "configured".to_owned());
        cfg.restart = fast_restarts(3);

        let handle = backend.spawn_instance(&cfg).await.expect("spawn");
        let first_pid = handle.pid.expect("a pid");
        assert_eq!(
            marker_line(&dir.join(first_pid.to_string())).await,
            handle.instance_id.to_string()
        );

        let killed = std::process::Command::new("kill")
            .args(["-KILL", &first_pid.to_string()])
            .status()
            .expect("kill");
        assert!(killed.success());

        let mut restarted = None;
        eventually("the child to be restarted", || {
            restarted = futures_util::FutureExt::now_or_never(backend.list_instances("phoenix"))
                .and_then(Result::ok)
                .and_then(|mut list| list.pop())
                .filter(|current| current.pid.is_some_and(|pid| pid != first_pid));
            restarted.is_some()
        })
        .await;
        let restarted = restarted.expect("restarted");
        let second_pid = restarted.pid.expect("a pid");
        assert_eq!(restarted.instance_id, handle.instance_id);
        assert_eq!(
            marker_line(&dir.join(second_pid.to_string())).await,
            handle.instance_id.to_string(),
            "the replacement registers under the same id"
        );
        assert!(alive(second_pid));
        assert_eq!(
            *recorder.exited.lock(),
            [("phoenix".to_owned(), handle.instance_id)]
        );
        assert!(recorder.given_up.lock().is_empty());

        backend.stop_instance(&handle).await.expect("stop");
        assert!(
            !alive(second_pid),
            "the original handle stops the replacement"
        );
        assert!(backend.list_instances("phoenix").await.unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_forced_stop_reports_the_confirmed_incarnation_for_cleanup() {
        let (backend, recorder) = observed_backend(CancellationToken::new());
        let (cfg, marker) = stubborn();
        let reservation = backend.spawn_instance(&cfg).await.unwrap();
        ignoring_sigterm(&marker).await;

        let local = backend
            .instances
            .write()
            .remove(&reservation.instance_id)
            .unwrap();
        local.stop(Duration::ZERO, "forced stop test").await;

        let stopped = recorder.stopped.lock();
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].0, cfg.name);
        assert_eq!(stopped[0].1, reservation.instance_id);
        assert!(!stopped[0].2.is_nil());
        assert!(recorder.exited.lock().is_empty());
    }

    /// A requested stop is not a crash: nothing is reported or restarted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_child_is_not_restarted() {
        let (backend, recorder) = observed_backend(CancellationToken::new());
        let dir = marker_dir();
        let mut cfg = sh(
            "stopped",
            r#"echo started >> "$1/starts"; exec sleep 60"#,
            &dir,
        );
        cfg.restart = fast_restarts(3);

        let handle = backend.spawn_instance(&cfg).await.expect("spawn");
        marker_line(&dir.join("starts")).await;
        backend.stop_instance(&handle).await.expect("stop");
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert!(backend.list_instances("stopped").await.unwrap().is_empty());
        assert!(recorder.exited.lock().is_empty());
        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1, "started once: {starts:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A child that dies just before the host shuts down, as on a terminal
    /// Ctrl+C that reaches the whole process group, is not restarted: the
    /// shutdown ends its backoff, and promptly.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_during_the_backoff_prevents_the_restart() {
        let cancel = CancellationToken::new();
        let (backend, recorder) = observed_backend(cancel.clone());
        let dir = marker_dir();
        let mut cfg = sh(
            "interrupted",
            r#"echo started >> "$1/starts"; exit 3"#,
            &dir,
        );
        cfg.restart = super::super::RestartPolicy {
            initial_backoff_ms: 5_000,
            max_backoff_ms: 5_000,
            ..fast_restarts(3)
        };

        backend.spawn_instance(&cfg).await.expect("spawn");
        eventually("the exit to be reported", || {
            !recorder.exited.lock().is_empty()
        })
        .await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), backend.stop_all())
            .await
            .expect("the backoff ends with the shutdown");
        tokio::time::sleep(Duration::from_millis(100)).await;

        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1, "never restarted: {starts:?}");
        assert!(recorder.given_up.lock().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A child that keeps exiting, with code 0 as well, is restarted
    /// `max_restarts` times, then given up: untracked and reported.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_keeps_exiting_is_given_up() {
        let (backend, recorder) = observed_backend(CancellationToken::new());
        let dir = marker_dir();
        let mut cfg = sh("crasher", r#"echo started >> "$1/starts"; exit 0"#, &dir);
        cfg.restart = fast_restarts(2);

        let handle = backend.spawn_instance(&cfg).await.expect("spawn");
        eventually("the child to be given up", || {
            !recorder.given_up.lock().is_empty()
        })
        .await;

        assert_eq!(
            *recorder.given_up.lock(),
            [("crasher".to_owned(), handle.instance_id)]
        );
        assert_eq!(
            *recorder.exited.lock(),
            vec![("crasher".to_owned(), handle.instance_id); 3]
        );
        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 3, "started, then restarted twice");
        assert!(backend.list_instances("crasher").await.unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `stop_instance` during the restart backoff returns at once: the child
    /// is neither restarted nor reported given up.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_instance_during_the_backoff_prevents_the_restart() {
        let (backend, recorder) = observed_backend(CancellationToken::new());
        let dir = marker_dir();
        let mut cfg = sh(
            "backing-off",
            r#"echo started >> "$1/starts"; exit 3"#,
            &dir,
        );
        cfg.restart = super::super::RestartPolicy {
            initial_backoff_ms: 5_000,
            max_backoff_ms: 5_000,
            ..fast_restarts(3)
        };

        let handle = backend.spawn_instance(&cfg).await.expect("spawn");
        eventually("the exit to be reported", || {
            !recorder.exited.lock().is_empty()
        })
        .await;
        tokio::time::timeout(Duration::from_secs(1), backend.stop_instance(&handle))
            .await
            .expect("the stop ends the backoff")
            .expect("stop");
        tokio::time::sleep(Duration::from_millis(100)).await;

        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1, "never restarted: {starts:?}");
        assert!(recorder.given_up.lock().is_empty());
        assert!(
            backend
                .list_instances("backing-off")
                .await
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A respawn that fails, here because the executable is gone, counts as
    /// another exit, until the budget is spent and the child is given up.
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_respawns_end_in_a_given_up_child() {
        use std::os::unix::fs::PermissionsExt;

        let (backend, recorder) = observed_backend(CancellationToken::new());
        let dir = marker_dir();
        let binary = dir.join("vanishing");
        // The first run removes its own executable, so every respawn fails.
        std::fs::write(&binary, "#!/bin/sh\nrm -f \"$0\"\nexit 1\n").expect("write script");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut cfg = OopGearConfig::new("vanishing", BackendKind::LocalProcess);
        cfg.binary = Some(binary.clone());
        cfg.restart = fast_restarts(3);

        let handle = backend.spawn_instance(&cfg).await.expect("spawn");
        eventually("the child to be given up", || {
            !recorder.given_up.lock().is_empty()
        })
        .await;

        assert!(!binary.exists());
        assert_eq!(
            *recorder.given_up.lock(),
            [("vanishing".to_owned(), handle.instance_id)]
        );
        assert_eq!(
            recorder.exited.lock().len(),
            1,
            "only the one process that ran exited"
        );
        assert!(
            backend
                .list_instances("vanishing")
                .await
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Counts the incarnations started when an exit report finishes.
    #[cfg(unix)]
    struct SlowReporter {
        dir: PathBuf,
        started_at_report_end: parking_lot::Mutex<Vec<usize>>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl ChildObserver for SlowReporter {
        async fn child_exited(&self, _gear: &str, _instance_id: Uuid) {
            // Far longer than the backoff: a restart that did not wait for
            // the report would have started meanwhile.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let started = std::fs::read_dir(&self.dir).map_or(0, Iterator::count);
            self.started_at_report_end.lock().push(started);
        }

        fn child_given_up(&self, _gear: &str, _instance_id: Uuid) {}
    }

    /// The exit is reported, and its directory records gone, before the
    /// replacement starts under the same id.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_exit_is_reported_before_the_restart() {
        let backend = test_backend();
        let dir = marker_dir();
        let reporter = Arc::new(SlowReporter {
            dir: dir.clone(),
            started_at_report_end: parking_lot::Mutex::default(),
        });
        backend.set_observer(Arc::clone(&reporter) as Arc<dyn ChildObserver>);
        // The first incarnation exits at once; later ones keep running.
        let mut cfg = sh(
            "ordered",
            r#"echo up > "$1/$$"; [ "$(ls "$1" | wc -l)" -gt 1 ] && exec sleep 60; exit 1"#,
            &dir,
        );
        cfg.restart = fast_restarts(3);

        let handle = backend.spawn_instance(&cfg).await.expect("spawn");
        eventually("the replacement to start", || {
            std::fs::read_dir(&dir).map_or(0, Iterator::count) == 2
        })
        .await;

        assert_eq!(
            *reporter.started_at_report_end.lock(),
            [1],
            "only the crashed incarnation had started when the report ended"
        );
        backend.stop_instance(&handle).await.expect("stop");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An unusable restart policy is refused before anything is spawned.
    #[tokio::test]
    async fn an_invalid_restart_policy_is_refused() {
        let backend = test_backend();
        let mut cfg = OopGearConfig::new("invalid", BackendKind::LocalProcess);
        cfg.binary = Some(PathBuf::from("/bin/sleep"));
        cfg.restart = super::super::RestartPolicy {
            window_secs: 0,
            ..fast_restarts(1)
        };

        let err = backend.spawn_instance(&cfg).await.unwrap_err();
        assert!(format!("{err:#}").contains("window_secs"), "{err:#}");
        assert!(backend.list_instances("invalid").await.unwrap().is_empty());
    }

    /// A shutdown run that panics still ends every wait for it.
    #[tokio::test]
    async fn a_panicking_shutdown_run_releases_its_waiters() {
        let shutdown = Arc::new(Shutdown {
            instances: Arc::new(RwLock::new(HashMap::new())),
            stopping: std::sync::atomic::AtomicBool::new(false),
            started: std::sync::atomic::AtomicBool::new(false),
            done: tokio::sync::watch::Sender::new(false),
        });

        let first = tokio::time::timeout(
            Duration::from_secs(5),
            shutdown.run_with(|_| Box::pin(async { panic!("the run failed") })),
        )
        .await;
        let second = tokio::time::timeout(Duration::from_secs(5), shutdown.run()).await;

        assert!(first.is_ok(), "the waiter of the panicking run returns");
        assert!(second.is_ok(), "a later waiter returns too");
    }
}

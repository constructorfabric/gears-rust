//! Backend abstraction for out-of-process gear management
//!
//! This gear provides traits and types for spawning and managing `OoP` gear instances.

use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

/// The kind of backend used to spawn and manage gear instances
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    LocalProcess,
    K8s,
    Static,
    Mock,
}

/// Configuration for an out-of-process gear
pub struct OopGearConfig {
    pub name: String,
    pub binary: Option<PathBuf>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub working_directory: Option<String>,
    pub backend: BackendKind,
    pub version: Option<String>,
    /// How a crashed instance is restarted (local process backend).
    pub restart: RestartPolicy,
}

impl OopGearConfig {
    pub fn new(name: impl Into<String>, backend: BackendKind) -> Self {
        Self {
            name: name.into(),
            binary: None,
            args: Vec::new(),
            env: HashMap::new(),
            working_directory: None,
            backend,
            version: None,
            restart: RestartPolicy::default(),
        }
    }
}

/// A handle to a running gear instance
#[derive(Clone)]
pub struct InstanceHandle {
    pub gear: String,
    pub instance_id: Uuid,
    pub backend: BackendKind,
    pub pid: Option<u32>,
    pub created_at: Instant,
}

impl std::fmt::Debug for InstanceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceHandle")
            .field("gear", &self.gear)
            .field("instance_id", &self.instance_id)
            .field("backend", &self.backend)
            .field("pid", &self.pid)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Trait for backends that can spawn and manage gear instances
#[async_trait]
pub trait GearRuntimeBackend: Send + Sync {
    async fn spawn_instance(&self, cfg: &OopGearConfig) -> Result<InstanceHandle>;
    async fn stop_instance(&self, handle: &InstanceHandle) -> Result<()>;
    async fn list_instances(&self, gear: &str) -> Result<Vec<InstanceHandle>>;
}

/// Receives the supervision events of a backend that restarts crashed
/// children (Profile 2). The host installs one through
/// [`OopBackend::observe_children`] to keep the directory and its readiness
/// in step with its children.
#[async_trait]
pub trait ChildObserver: Send + Sync {
    /// `instance_id` of `gear` exited without being asked to. Called before
    /// any restart, which reuses `instance_id`: the host removes the dead
    /// instance's directory records here rather than waiting for its lease
    /// to expire. The backend bounds the call; it should not block long.
    async fn child_exited(&self, gear: &str, instance_id: Uuid);

    /// Reserve a host-local registration scope before a supervised spawn.
    /// Returns whether the child should attach its incarnation to registration.
    fn child_started(&self, _instance_id: Uuid, _incarnation: Uuid) -> bool {
        false
    }

    /// Release the scope if process creation failed.
    fn child_spawn_failed(&self, _instance_id: Uuid, _incarnation: Uuid) {}

    /// Report the exit with the exact incarnation when the backend provides it.
    async fn child_exited_with_incarnation(
        &self,
        gear: &str,
        instance_id: Uuid,
        _incarnation: Uuid,
    ) {
        self.child_exited(gear, instance_id).await;
    }

    /// Report a confirmed stop without classifying it as a crash.
    async fn child_stopped(&self, _gear: &str, _instance_id: Uuid, _incarnation: Uuid) {}

    /// The restart budget of `instance_id` of `gear` is spent, or restarts
    /// are off (`max_restarts: 0`): the backend no longer runs it, and the
    /// host reports itself degraded.
    fn child_given_up(&self, gear: &str, instance_id: Uuid);
}

/// Configuration passed to `OopBackend::spawn`
pub struct OopSpawnConfig {
    pub gear_name: String,
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub working_directory: Option<String>,
    /// How a crashed instance is restarted; backends that do not supervise
    /// their children ignore it.
    pub restart: RestartPolicy,
}

/// A type-erased backend for spawning `OoP` gears.
///
/// This trait is used by `HostRuntime` to spawn `OoP` gears after the start phase.
#[async_trait]
pub trait OopBackend: Send + Sync {
    /// Spawn an `OoP` gear instance.
    async fn spawn(&self, config: OopSpawnConfig) -> Result<()>;

    /// Stop every spawned instance and wait for it to end: the runtime calls
    /// it when startup fails after a spawn, and at shutdown. The runtime waits
    /// at most its shutdown deadline, then stops its in-process gears anyway.
    async fn shutdown_all(&self);

    /// Install the observer of child exits, restarts given up and the like.
    /// The runtime calls it once, before the first spawn. Backends that do
    /// not supervise their children ignore it.
    fn observe_children(&self, observer: Arc<dyn ChildObserver>) {
        let _ = observer;
    }
}

pub mod local;
pub mod log_forwarder;
pub mod restart;

pub use local::LocalProcessBackend;
pub use restart::{MAX_RESTARTS_LIMIT, RestartPolicy};

/// Adapter that implements `OopBackend` trait for `LocalProcessBackend`.
///
/// This allows `LocalProcessBackend` to be used by `HostRuntime` for spawning `OoP` gears.
#[async_trait]
impl OopBackend for LocalProcessBackend {
    async fn spawn(&self, config: OopSpawnConfig) -> Result<()> {
        let mut oop_config = OopGearConfig::new(&config.gear_name, BackendKind::LocalProcess);
        oop_config.binary = Some(config.binary);
        oop_config.args = config.args;
        oop_config.env = config.env;
        oop_config.working_directory = config.working_directory;
        oop_config.restart = config.restart;

        self.spawn_instance(&oop_config).await?;
        Ok(())
    }

    fn observe_children(&self, observer: Arc<dyn ChildObserver>) {
        self.set_observer(observer);
    }

    async fn shutdown_all(&self) {
        // Stops and joins every instance still tracked, now: a failed startup
        // ends its children without cancelling the host's (possibly borrowed)
        // token. The cancellation task stops whatever is left on shutdown.
        self.stop_all().await;
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_oop_gear_config_builder() {
        let mut cfg = OopGearConfig::new("my_gear", BackendKind::LocalProcess);
        cfg.binary = Some(PathBuf::from("/usr/bin/myapp"));
        cfg.args = vec!["--port".to_owned(), "8080".to_owned()];
        cfg.env.insert("LOG_LEVEL".to_owned(), "debug".to_owned());
        cfg.version = Some("1.0.0".to_owned());

        assert_eq!(cfg.name, "my_gear");
        assert_eq!(cfg.backend, BackendKind::LocalProcess);
        assert_eq!(cfg.binary, Some(PathBuf::from("/usr/bin/myapp")));
        assert_eq!(cfg.args.len(), 2);
        assert_eq!(cfg.env.len(), 1);
        assert_eq!(cfg.version, Some("1.0.0".to_owned()));
    }

    #[test]
    fn test_backend_kind_equality() {
        assert_eq!(BackendKind::LocalProcess, BackendKind::LocalProcess);
        assert_ne!(BackendKind::LocalProcess, BackendKind::K8s);
        assert_ne!(BackendKind::K8s, BackendKind::Static);
        assert_ne!(BackendKind::Static, BackendKind::Mock);
    }

    #[test]
    fn test_instance_handle_debug() {
        let instance_id = Uuid::new_v4();
        let handle = InstanceHandle {
            gear: "test_gear".to_owned(),
            instance_id,
            backend: BackendKind::LocalProcess,
            pid: Some(12345),
            created_at: Instant::now(),
        };

        let debug_str = format!("{handle:?}");
        assert!(debug_str.contains("test_gear"));
        assert!(debug_str.contains(&instance_id.to_string()));
        assert!(debug_str.contains("LocalProcess"));
        assert!(debug_str.contains("12345"));
    }
}

//! The configuration of the example.

use authn_resolver_sdk::ClientCredentialsConfig;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Settings of the example worker.
#[derive(Debug, Clone, Serialize, Deserialize, toolkit::ExpandVars)]
#[serde(default, deny_unknown_fields)]
pub struct ExampleConfig {
    /// Whether the worker runs. With `false` the gear only declares the
    /// task type, and a worker in another process does the work.
    pub worker_enabled: bool,
    /// Whether the gear declares the task type. Exactly one process
    /// declares it: the one whose Types Registry the engine reads. A
    /// process that only runs the worker sets `false`.
    pub declare_type: bool,
    /// The queue the worker takes tasks from.
    pub queue: String,
    /// The name the worker gives itself.
    pub worker_id: String,
    /// How many tasks the worker runs at once.
    pub concurrency: u32,
    /// The client the worker signs in as. The worker needs it when the
    /// engine runs in another process: the engine takes no call without a
    /// token. The subject and the tenant of the client are the ones the
    /// worker acts as, and `tenant_id` and `subject_id` are not used.
    #[expand_vars]
    pub client_credentials: Option<ClientCredentialsConfig>,
    /// The tenant whose tasks the worker does. A worker sees the tasks its
    /// caller may claim; in this example that is one tenant.
    pub tenant_id: Uuid,
    /// The subject the worker acts as.
    pub subject_id: Uuid,
    /// The pause after each step of an export, in milliseconds. It makes
    /// the progress visible.
    pub step_delay_ms: u64,
    /// The time between heartbeats, in milliseconds. A cancel or a pause
    /// reaches the handler with the next heartbeat, so this is also how
    /// fast the worker hears of them.
    pub heartbeat_interval_ms: u64,
}

impl Default for ExampleConfig {
    fn default() -> Self {
        Self {
            worker_enabled: true,
            declare_type: true,
            queue: task_engine_sdk::gts::DEFAULT_QUEUE.to_owned(),
            worker_id: "report-export-1".to_owned(),
            concurrency: 2,
            client_credentials: None,
            tenant_id: toolkit_security::constants::DEFAULT_TENANT_ID,
            subject_id: toolkit_security::constants::DEFAULT_SUBJECT_ID,
            step_delay_ms: 200,
            heartbeat_interval_ms: 2_000,
        }
    }
}

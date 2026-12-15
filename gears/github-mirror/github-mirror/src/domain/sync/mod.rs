//! The sync engine for one repository (DESIGN §4 "Task Queue and Scheduling
//! Architecture"), ported from the reference implementation's `engine` and
//! `scheduler` crates.
//!
//! - [`task`]: [`ExtractionTask`], [`TaskKind`], [`TaskPhase`], [`TaskStatus`], [`TaskPriority`], [`Lane`].
//! - [`queue`]: [`TaskQueue`] — indexed in-memory enqueue / claim / complete.
//! - [`worker`]: [`Worker`] trait and [`WorkerDispatcher`].
//! - [`runner`]: [`RepoPhaseRunner`] — phase-ordered executor.
//! - [`mirror_worker`]: the gear's own [`Worker`], fetching through the GitHub
//!   port and writing through the sync writer.
//! - [`change_gate`]: [`ChangeGate`] — decides which entities need refining.
//! - [`sweep_watermark`]: [`SweepWatermark`] — incremental sweep bounds.
//! - [`verification`]: [`CountGap`] — declared versus stored count repair.
//! - [`pool`]: [`SyncPoolRunner`] — one level up, decides *which repository*
//!   syncs next, a tenant at a time; everything else here decides what happens
//!   inside one of those syncs.

pub mod change_gate;
pub mod conversations;
pub mod mirror_worker;
pub mod pool;
pub mod queue;
mod read_ahead;
pub mod runner;
pub mod sweep_watermark;
pub mod task;
pub mod telemetry;
pub mod verification;
pub mod worker;

pub use change_gate::{ChangeGate, GateInputs, GateReason};
pub use conversations::{ConversationStats, group_conversations};
pub use mirror_worker::{MirrorWorker, RunState};
pub use pool::SyncPoolRunner;
pub use queue::{TaskCounts, TaskQueue};
pub use runner::{RepoPhaseRunner, RunReport, TaskFailure};
pub use sweep_watermark::SweepWatermark;
pub use task::{
    Entity, ExtractionTask, Family, Lane, NewTask, TaskKind, TaskPhase, TaskPriority, TaskStatus,
};
pub use telemetry::{
    GithubApi, RequestOutcome, SessionTelemetry, TelemetryEntry, TelemetryLine, TelemetrySnapshot,
};
pub use verification::{CountGap, GapOutcome, MAX_REPAIR};
pub use worker::{Worker, WorkerContext, WorkerDispatcher};

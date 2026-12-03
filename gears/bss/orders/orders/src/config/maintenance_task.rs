//! The maintenance task allowlist (08 §3.5). Depends only on serde: the D-184 compile-fail
//! fixtures in `orders-capability-tests` include this file unchanged with the capability module.
use serde::Deserialize;

/// The closed set of lifecycle-owned maintenance work (08 §3.5) an operator can allowlist in
/// [`super::MaintenanceConfig::tasks`]. Nothing else may use it; the maintenance authority grants
/// exactly the configured tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceTask {
    /// Per-state TTL expiry.
    StateExpiry,
    /// Draft auto-void.
    DraftAutoVoid,
    /// Idempotency-window cleanup and unresolved-execution discovery.
    IdempotencyCleanup,
    /// Bounded purge of the retention stores.
    RetentionPurge,
    /// Read-only audit chain and checkpoint verification.
    AuditVerification,
    /// Audit checkpoint capture.
    AuditCheckpoint,
}

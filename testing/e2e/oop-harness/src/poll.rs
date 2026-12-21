//! The shared time bounds. Tests never sleep for a fixed time: they poll a
//! condition every [`RECHECK`] until a deadline.

use std::time::Duration;

/// Deadline for a process to start and become ready.
pub const STARTUP: Duration = Duration::from_secs(30);
/// Bound of one HTTP or gRPC call.
pub(crate) const CALL: Duration = Duration::from_secs(3);
/// Bound for a child to exit after it was signalled.
pub(crate) const REAP: Duration = Duration::from_secs(5);
/// Interval between two probes.
pub const RECHECK: Duration = Duration::from_millis(40);

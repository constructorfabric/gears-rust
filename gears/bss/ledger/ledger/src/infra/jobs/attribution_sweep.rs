//! Payer attribution drift detection (design §4.7).
//!
//! Posting checks that an entry has one payer (`MissingPayer`, `MixedPayer`). The planned
//! sweep checks whether that payer still matches the live hierarchy. Each posted line
//! identifies the payer, seller and resource tenant. The expected payer is the nearest
//! `self_managed` ancestor of `resource_tenant_id`.
//!
//! [`AttributionSweepJob::run`] currently logs inactivity at debug level. The job has no
//! `PlatformTenantResolverApi` client, so tests need no resolver. Start the `serve`
//! ticker only once the job can perform the check.
//!
//! The sweep will enumerate posted lines under the all-tenants system scope, as in
//! [`crate::infra::jobs::tieout`] and [`crate::infra::jobs::verifier`]. On a mismatch
//! with `payer_tenant_id`, `self.publisher` will emit a fire-and-forget
//! [`PayerAttributionDrift`](crate::infra::events::payloads::AlarmCategory::PayerAttributionDrift)
//! alarm. [`crate::infra::events::alarm_catalog`] defines severity and routing.

use std::sync::Arc;

use toolkit_db::{DbError, legacy::DBProvider};

use crate::infra::events::publisher::LedgerEventPublisher;

/// Failure of an attribution sweep. Mirrors the chain Verifier's error shape
/// ([`crate::infra::jobs::verifier::VerifyError`]): raised ONLY on an
/// infrastructure fault (DB unreachable / read failure). Detected drift will be
/// reported via an alarm, never as `Err` — same as tie-out and the Verifier.
///
/// In the MVP no-op seam no variant is constructed yet; it exists so the
/// resolver-wired future slots in without changing the public signature.
#[derive(Debug, thiserror::Error)]
pub enum SweepError {
    /// Storage / connection failure (driver text bounded by the caller).
    #[error("attribution-sweep db error: {0}")]
    Db(String),
}

/// The `payer-attribution-drift` detective sweep (§4.7).
///
/// Holds the wiring the resolver-backed future needs — a database provider for
/// the cross-tenant line enumeration and the event publisher for the
/// out-of-band drift alarm — even though the MVP `run()` touches neither.
pub struct AttributionSweepJob {
    /// Database provider for the (future) cross-tenant line enumeration.
    db: DBProvider<DbError>,
    /// Publisher for the (future) out-of-band `PayerAttributionDrift` alarm.
    publisher: Arc<LedgerEventPublisher>,
}

impl AttributionSweepJob {
    /// Build the job over one database provider and the event publisher.
    #[must_use]
    pub fn new(db: DBProvider<DbError>, publisher: Arc<LedgerEventPublisher>) -> Self {
        Self { db, publisher }
    }

    /// Log that drift detection is inactive until this job has a tenant resolver.
    ///
    /// # Errors
    ///
    /// Currently always returns `Ok(())`. [`SweepError::Db`] is reserved for read
    /// failures. Drift will trigger an alarm.
    #[allow(
        clippy::unused_async,
        reason = "async kept to match the resolver-wired future + the other jobs' run() shape"
    )]
    pub async fn run(&self) -> Result<(), SweepError> {
        // Touch the held wiring so it is not dead-code in the MVP seam; the
        // resolver-wired future enumerates lines via `self.db` and alarms via
        // `self.publisher`.
        let _ = (&self.db, &self.publisher);
        tracing::debug!(
            "bss-ledger: attribution-drift sweep is inactive pending the AuthZ/Tenant resolver \
             (§4.7 payer-attribution-drift detective seam); no-op"
        );
        Ok(())
    }
}

//! The writers of one tenant that can be inside a database transaction at the
//! same time.
//!
//! The writers of a tenant take turns on its write row, see
//! [`super::user_group::with_tenant_write`]. A writer that waits for the row
//! holds a connection of the pool. A bulk change of one tenant could so take
//! every connection, and then all other tenants wait too. Therefore only
//! [`WRITERS_PER_TENANT`] writers of a tenant open a transaction. The others
//! wait here, without a connection, in the order in which they came.
//!
//! The limit is per process. It does not come from the size of the pool,
//! because `toolkit-db` does not tell it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::domain::error::DomainError;

/// One writer works. The next one already waits for the row, so that no time
/// is lost between them. More would not make the tenant faster.
const WRITERS_PER_TENANT: usize = 2;

/// How long a writer waits here before the request fails.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

static WRITERS: LazyLock<TenantWriters> =
    LazyLock::new(|| TenantWriters::new(WRITERS_PER_TENANT, LONGEST_WAIT));

/// Wait until the caller may open a write transaction for the tenant. The turn
/// ends when the permit is dropped.
///
/// # Errors
///
/// [`DomainError::ServiceUnavailable`] after [`LONGEST_WAIT`].
pub(super) async fn turn(tenant_id: Uuid) -> Result<OwnedSemaphorePermit, DomainError> {
    WRITERS.turn(tenant_id).await
}

struct TenantWriters {
    per_tenant: usize,
    longest_wait: Duration,
    /// Only the writers themselves keep the semaphore of a tenant alive.
    tenants: Mutex<HashMap<Uuid, Weak<Semaphore>>>,
}

impl TenantWriters {
    fn new(per_tenant: usize, longest_wait: Duration) -> Self {
        Self {
            per_tenant,
            longest_wait,
            tenants: Mutex::default(),
        }
    }

    async fn turn(&self, tenant_id: Uuid) -> Result<OwnedSemaphorePermit, DomainError> {
        let turn = self.semaphore(tenant_id).acquire_owned();
        match tokio::time::timeout(self.longest_wait, turn).await {
            Ok(Ok(permit)) => Ok(permit),
            // Nobody closes the semaphore.
            Ok(Err(closed)) => Err(DomainError::internal(closed.to_string())),
            Err(_elapsed) => Err(DomainError::service_unavailable(
                "too many changes in this tenant are waiting",
            )),
        }
    }

    fn semaphore(&self, tenant_id: Uuid) -> Arc<Semaphore> {
        let mut tenants = self.tenants.lock();
        if let Some(semaphore) = tenants.get(&tenant_id).and_then(Weak::upgrade) {
            return semaphore;
        }
        tenants.retain(|_, semaphore| semaphore.strong_count() > 0);
        let semaphore = Arc::new(Semaphore::new(self.per_tenant));
        tenants.insert(tenant_id, Arc::downgrade(&semaphore));
        semaphore
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tenant_writers_tests.rs"]
mod tenant_writers_tests;

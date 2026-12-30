//! The limits of one node on work that goes to the database: how many
//! requests work at once, and how much of that one caller may take.
//!
//! The REST layer and the claim service share them. A claim holds no
//! permit while it waits for work; it takes one for each short look at
//! the database (DESIGN §3.9).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::config::AdmissionConfig;
use crate::domain::error::DomainError;

/// The shared admission permits of one node.
#[domain_model]
#[derive(Debug)]
pub struct Gate {
    permits: Arc<Semaphore>,
    wait: Duration,
    retry_after_secs: u32,
}

impl Gate {
    /// The shared permits as the configuration sets them.
    #[must_use]
    pub fn new(config: &AdmissionConfig) -> Self {
        let permits = usize::try_from(config.max_inflight_requests)
            .unwrap_or(Semaphore::MAX_PERMITS)
            .min(Semaphore::MAX_PERMITS);
        Self {
            permits: Arc::new(Semaphore::new(permits)),
            wait: Duration::from_millis(u64::from(config.acquire_timeout_ms)),
            retry_after_secs: config.retry_after_secs,
        }
    }

    /// Takes one permit, and waits for it no longer than the configured
    /// time.
    ///
    /// # Errors
    ///
    /// [`DomainError::Overloaded`] when no permit came free in time.
    pub async fn enter(&self) -> Result<OwnedSemaphorePermit, DomainError> {
        let permit = Arc::clone(&self.permits).acquire_owned();
        // The semaphore is never closed; a timeout is the only way not to
        // get a permit.
        if let Ok(Ok(permit)) = tokio::time::timeout(self.wait, permit).await {
            return Ok(permit);
        }
        Err(self.refusal())
    }

    /// The answer to a caller that gets no permit.
    #[must_use]
    pub const fn refusal(&self) -> DomainError {
        DomainError::Overloaded {
            retry_after_secs: self.retry_after_secs,
        }
    }

    /// Permits that are free now.
    #[must_use]
    pub fn free(&self) -> usize {
        self.permits.available_permits()
    }
}

/// A cap on how much of a node-wide limit one caller holds at one time,
/// so that one subject cannot take all of it from the others.
#[domain_model]
#[derive(Debug)]
pub struct Shares {
    /// Most places of one caller; zero for no cap.
    most: usize,
    held: Mutex<HashMap<Uuid, usize>>,
}

/// One place of a caller, given back when it is dropped.
#[domain_model]
#[derive(Debug)]
pub struct Share {
    shares: Arc<Shares>,
    caller: Uuid,
}

impl Shares {
    /// Shares of at most `most` places for each caller; zero sets no cap.
    #[must_use]
    pub fn new(most: u32) -> Arc<Self> {
        Arc::new(Self {
            most: usize::try_from(most).unwrap_or(usize::MAX),
            held: Mutex::new(HashMap::new()),
        })
    }

    /// Takes one place for `caller`; `None` when the caller holds its
    /// whole share.
    #[must_use]
    pub fn take(self: &Arc<Self>, caller: Uuid) -> Option<Share> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let places = held.entry(caller).or_insert(0);
        if self.most > 0 && *places >= self.most {
            return None;
        }
        *places += 1;
        Some(Share {
            shares: Arc::clone(self),
            caller,
        })
    }

    /// Places `caller` holds now.
    #[must_use]
    pub fn held_by(&self, caller: Uuid) -> usize {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.get(&caller).copied().unwrap_or(0)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut held = self
            .shares
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(places) = held.get_mut(&self.caller) {
            *places = places.saturating_sub(1);
            // Callers that hold nothing take no memory.
            if *places == 0 {
                held.remove(&self.caller);
            }
        }
    }
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod gate_tests;

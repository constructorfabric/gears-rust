use std::sync::Arc;

use event_broker_sdk::backend::Phase;
use tokio::sync::watch;

use crate::domain::backend;

/// The startup phase of every registry entry, by its name.
///
/// The one place that decides whether this instance may serve: its health
/// check, the gate on its routes and its registration with `DirectoryService`
/// all ask it, so they cannot disagree.
#[derive(Debug)]
pub struct Startup {
    /// In name order, as [`pending`](Self::pending) reports them.
    phases: Vec<(backend::Name, watch::Receiver<Phase>)>,
}

impl Startup {
    /// The startup of the entries in `phases`, given in name order.
    #[must_use]
    pub fn new(phases: Vec<(backend::Name, watch::Receiver<Phase>)>) -> Self {
        Self { phases }
    }

    /// The startup of an instance that builds no backend: complete from the
    /// first.
    #[must_use]
    pub fn empty() -> Arc<Self> {
        Arc::new(Self::new(Vec::new()))
    }

    /// The first entry, in name order, that has not started; `None` once all
    /// have, and from then on, since no backend takes its start back.
    #[must_use]
    pub fn pending(&self) -> Option<&backend::Name> {
        self.phases
            .iter()
            .find(|(_, phase)| *phase.borrow() != Phase::Started)
            .map(|(name, _)| name)
    }

    /// Returns once [`pending`](Self::pending) is `None`.
    ///
    /// # Errors
    ///
    /// An entry's signal closed without `Started`: a fault in its plugin,
    /// since a backend keeps the signal for as long as it lives.
    pub async fn completed(&self) -> anyhow::Result<()> {
        for (name, phase) in &self.phases {
            let mut phase = phase.clone();
            if phase
                .wait_for(|phase| *phase == Phase::Started)
                .await
                .is_err()
            {
                anyhow::bail!(
                    "storage backend '{name}' dropped its startup signal before it started"
                );
            }
        }
        Ok(())
    }
}

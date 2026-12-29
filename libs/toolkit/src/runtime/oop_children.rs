//! Directory cleanup and readiness reporting for supervised Profile 2 children.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use super::readiness::DependencyChecker;
use crate::backends::ChildObserver;
use crate::client_hub::ClientHub;
use crate::directory::{
    DirectoryClient, DirectoryLeaseConflict, DirectoryNotFound, RegisterAck, RegisterInstanceInfo,
    RegistrationLease,
};

type ChildLeases = HashMap<(String, String), RegistrationLease>;

struct Child {
    instance_id: Uuid,
    /// Closing and registration are serialized. An in-flight registration
    /// either supplies an exact lease to cleanup or sees the child closed.
    leases: tokio::sync::Mutex<Option<ChildLeases>>,
}

/// Host-local receipt tracking for the Directory listener used by Profile 2
/// children. The registration RPC records acknowledgments here before sending
/// them to the child, so cleanup still has the lease if a reply is lost.
#[derive(Default)]
pub struct ChildRegistrationTracker {
    children: parking_lot::Mutex<HashMap<Uuid, Arc<Child>>>,
}

impl ChildRegistrationTracker {
    fn open(&self, instance_id: Uuid, incarnation: Uuid) {
        self.children.lock().insert(
            incarnation,
            Arc::new(Child {
                instance_id,
                leases: tokio::sync::Mutex::new(Some(HashMap::new())),
            }),
        );
    }

    fn remove(&self, instance_id: Uuid, incarnation: Uuid) -> Option<Arc<Child>> {
        let mut children = self.children.lock();
        if children.get(&incarnation)?.instance_id != instance_id {
            return None;
        }
        children.remove(&incarnation)
    }

    /// Register on behalf of an active supervised child and record the
    /// acknowledgment for host-local crash cleanup.
    ///
    /// # Errors
    /// Rejects requests from closed incarnations and propagates Directory
    /// registration errors.
    pub async fn register(
        &self,
        directory: &dyn DirectoryClient,
        incarnation: Uuid,
        info: RegisterInstanceInfo,
    ) -> anyhow::Result<RegisterAck> {
        let child = self
            .children
            .lock()
            .get(&incarnation)
            .cloned()
            .ok_or(DirectoryLeaseConflict)?;
        let mut tracking = child.leases.lock().await;
        let leases = tracking.as_mut().ok_or(DirectoryLeaseConflict)?;
        let key = (info.gear.clone(), info.instance_id.clone());
        let ack = directory.register_with_lease(info).await?;
        leases.insert(key, ack.lease);
        Ok(ack)
    }

    async fn deregister(
        &self,
        directory: Arc<dyn DirectoryClient>,
        instance_id: Uuid,
        incarnation: Uuid,
    ) {
        let Some(child) = self.remove(instance_id, incarnation) else {
            return;
        };
        // Once the incarnation has been removed, keep its cleanup independent
        // of a bounded supervisor wait or a concurrent host stop.
        let cleanup = tokio::spawn(async move {
            let leases = child.leases.lock().await.take().unwrap_or_default();
            for ((gear, id), lease) in leases {
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    directory.deregister_instance(&gear, &id, lease),
                )
                .await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error))
                        if error.is::<DirectoryLeaseConflict>()
                            || error.is::<DirectoryNotFound>() => {}
                    Ok(Err(error)) => {
                        tracing::warn!(gear, %instance_id, %error, "could not close the exited child's registration");
                    }
                    Err(error) => {
                        tracing::warn!(gear, %instance_id, %error, "timed out closing the exited child's registration");
                    }
                }
            }
        });
        if let Err(error) = cleanup.await {
            tracing::warn!(%instance_id, %error, "child registration cleanup failed");
        }
    }
}

pub struct HostChildObserver {
    hub: Arc<ClientHub>,
    tracker: Arc<ChildRegistrationTracker>,
    readiness: Arc<DependencyChecker>,
}

impl HostChildObserver {
    pub fn new(
        hub: Arc<ClientHub>,
        tracker: Arc<ChildRegistrationTracker>,
        readiness: Arc<DependencyChecker>,
    ) -> Self {
        Self {
            hub,
            tracker,
            readiness,
        }
    }
}

#[async_trait]
impl ChildObserver for HostChildObserver {
    fn child_started(&self, instance_id: Uuid, incarnation: Uuid) -> bool {
        self.tracker.open(instance_id, incarnation);
        true
    }

    fn child_spawn_failed(&self, instance_id: Uuid, incarnation: Uuid) {
        self.tracker.remove(instance_id, incarnation);
    }

    async fn child_exited(&self, gear: &str, instance_id: Uuid) {
        tracing::debug!(gear, %instance_id, "child exited without a supervised incarnation");
    }

    async fn child_exited_with_incarnation(&self, _: &str, instance_id: Uuid, incarnation: Uuid) {
        if let Ok(directory) = self.hub.get::<dyn DirectoryClient>() {
            self.tracker
                .deregister(directory, instance_id, incarnation)
                .await;
        } else {
            self.tracker.remove(instance_id, incarnation);
        }
    }

    async fn child_stopped(&self, gear: &str, instance_id: Uuid, incarnation: Uuid) {
        self.child_exited_with_incarnation(gear, instance_id, incarnation)
            .await;
    }

    fn child_given_up(&self, gear: &str, instance_id: Uuid) {
        tracing::warn!(
            gear,
            %instance_id,
            "the host reports itself degraded: an OoP gear it gave up restarting stays down"
        );
        self.readiness.mark_child_failed(gear);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::{ServiceEndpoint, test_support::ManagerDirectoryClient};
    use crate::runtime::GearManager;

    fn registration(gear: &str, id: Uuid) -> RegisterInstanceInfo {
        RegisterInstanceInfo::new(gear, id.to_string())
            .with_rest_endpoint(ServiceEndpoint::new("http://worker"))
    }

    #[tokio::test]
    async fn a_child_exit_cleans_up_its_multiple_registrations_before_restart() {
        let directory = Arc::new(ManagerDirectoryClient::new(Arc::new(GearManager::new())));
        let tracker = ChildRegistrationTracker::default();
        let id = Uuid::now_v7();
        let prior = Uuid::now_v7();
        let next = Uuid::now_v7();
        tracker.open(id, prior);
        let old = tracker
            .register(directory.as_ref(), prior, registration("child", id))
            .await
            .unwrap();
        tracker
            .register(
                directory.as_ref(),
                prior,
                registration("child-role", Uuid::now_v7()),
            )
            .await
            .unwrap();

        tracker.deregister(directory.clone(), id, prior).await;
        assert!(directory.list_all_instances().await.unwrap().is_empty());

        tracker.open(id, next);
        let current = tracker
            .register(directory.as_ref(), next, registration("child", id))
            .await
            .unwrap();
        assert_ne!(old.lease, current.lease);
        tracker.deregister(directory.clone(), id, prior).await;
        assert_eq!(directory.list_instances("child").await.unwrap().len(), 1);
        assert!(
            tracker
                .register(directory.as_ref(), prior, registration("child-role", id))
                .await
                .unwrap_err()
                .is::<DirectoryLeaseConflict>()
        );
    }

    #[tokio::test]
    async fn captured_old_lease_cannot_close_a_successor() {
        let directory = Arc::new(ManagerDirectoryClient::new(Arc::new(GearManager::new())));
        let tracker = ChildRegistrationTracker::default();
        let id = Uuid::now_v7();
        let incarnation = Uuid::now_v7();
        tracker.open(id, incarnation);
        let old = tracker
            .register(directory.as_ref(), incarnation, registration("child", id))
            .await
            .unwrap();
        directory
            .deregister_instance("child", &id.to_string(), old.lease)
            .await
            .unwrap();
        directory
            .register_with_lease(registration("child", id))
            .await
            .unwrap();
        tracker.deregister(directory.clone(), id, incarnation).await;
        assert_eq!(directory.list_instances("child").await.unwrap().len(), 1);
    }

    #[test]
    fn a_given_up_child_is_reported_on_readiness() {
        let readiness = Arc::new(DependencyChecker::new());
        let observer = HostChildObserver::new(
            Arc::new(ClientHub::new()),
            Arc::new(ChildRegistrationTracker::default()),
            Arc::clone(&readiness),
        );
        observer.child_given_up("calculator", Uuid::now_v7());
        assert_eq!(readiness.failed_children(), vec!["calculator".to_owned()]);
        assert!(readiness.is_ready(), "degraded, still in rotation");
    }
}

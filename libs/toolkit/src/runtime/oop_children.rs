//! The host's side of Profile 2 child supervision: what the runtime does when
//! its spawning backend reports that a child died or was given up.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use super::readiness::DependencyChecker;
use crate::backends::ChildObserver;
use crate::client_hub::ClientHub;
use crate::directory::DirectoryClient;

/// Removes a dead child's directory records and reports a child given up as
/// a degraded host on `/readyz` (still in rotation).
pub struct HostChildObserver {
    /// Read at each exit: the directory client is published during startup.
    client_hub: Arc<ClientHub>,
    readiness: Arc<DependencyChecker>,
}

impl HostChildObserver {
    pub fn new(client_hub: Arc<ClientHub>, readiness: Arc<DependencyChecker>) -> Self {
        Self {
            client_hub,
            readiness,
        }
    }
}

#[async_trait]
impl ChildObserver for HostChildObserver {
    async fn child_exited(&self, gear: &str, instance_id: Uuid) {
        let Ok(directory) = self.client_hub.get::<dyn DirectoryClient>() else {
            tracing::debug!(
                gear,
                %instance_id,
                "no DirectoryClient in ClientHub; the crashed instance's records stay until their lease expires"
            );
            return;
        };
        deregister_instance(directory.as_ref(), gear, instance_id).await;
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

/// Deregister every directory record of `instance_id`.
///
/// A child may register under a name other than its configuration key `gear`
/// (a composition's registration name), and under several names, so the
/// records are found by instance id; `gear` is deregistered as well in case
/// the listing missed a record without an endpoint.
async fn deregister_instance(directory: &dyn DirectoryClient, gear: &str, instance_id: Uuid) {
    let mut names = BTreeSet::from([gear.to_owned()]);
    match directory.list_all_instances().await {
        Ok(instances) => names.extend(
            instances
                .into_iter()
                .filter(|info| Uuid::parse_str(&info.instance_id).is_ok_and(|id| id == instance_id))
                .map(|info| info.gear),
        ),
        Err(error) => tracing::warn!(
            gear,
            %instance_id,
            %error,
            "could not list the directory; deregistering the crashed instance under its configured name only"
        ),
    }
    let instance = instance_id.to_string();
    for name in names {
        match directory.deregister_instance(&name, &instance).await {
            Ok(()) => tracing::info!(
                gear = %name,
                %instance_id,
                "deregistered the crashed OoP gear instance"
            ),
            Err(error) => tracing::warn!(
                gear = %name,
                %instance_id,
                %error,
                "failed to deregister the crashed OoP gear instance; its record stays until the lease expires"
            ),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::directory::test_support::ManagerDirectoryClient;
    use crate::directory::{RegisterInstanceInfo, ServiceEndpoint};
    use crate::runtime::GearManager;

    fn record(gear: &str, instance_id: Uuid) -> RegisterInstanceInfo {
        RegisterInstanceInfo::new(gear, instance_id.to_string())
            .with_rest_endpoint(ServiceEndpoint::new("http://127.0.0.1:8080"))
    }

    /// The crashed instance's records go, under every name it registered;
    /// another instance of the same gear stays.
    #[tokio::test]
    async fn deregisters_every_record_of_the_instance_only() {
        let manager = Arc::new(GearManager::new());
        let directory = ManagerDirectoryClient::new(Arc::clone(&manager));
        let crashed = Uuid::now_v7();
        let other = Uuid::now_v7();
        directory
            .register_instance(record("calculator", crashed))
            .await
            .expect("register");
        directory
            .register_instance(record("calculator-role", crashed))
            .await
            .expect("register");
        directory
            .register_instance(record("calculator", other))
            .await
            .expect("register");

        deregister_instance(&directory, "calculator", crashed).await;

        let left: Vec<(String, String)> = directory
            .list_all_instances()
            .await
            .expect("list")
            .into_iter()
            .map(|info| (info.gear, info.instance_id))
            .collect();
        assert_eq!(left, vec![("calculator".to_owned(), other.to_string())]);
    }

    /// With the directory published in the hub, an exit removes the dead
    /// instance's records.
    #[tokio::test]
    async fn an_exit_deregisters_through_the_hubs_directory() {
        let manager = Arc::new(GearManager::new());
        let directory = Arc::new(ManagerDirectoryClient::new(Arc::clone(&manager)));
        let crashed = Uuid::now_v7();
        directory
            .register_instance(record("calculator", crashed))
            .await
            .expect("register");
        let hub = Arc::new(ClientHub::new());
        hub.register::<dyn DirectoryClient>(directory.clone() as Arc<dyn DirectoryClient>);
        let observer = HostChildObserver::new(hub, Arc::new(DependencyChecker::new()));

        observer.child_exited("calculator", crashed).await;

        assert!(directory.list_all_instances().await.unwrap().is_empty());
    }

    /// A directory that cannot be listed.
    #[derive(Default)]
    struct Unlistable {
        deregistered: parking_lot::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl DirectoryClient for Unlistable {
        async fn resolve_grpc_service(&self, _: &str) -> anyhow::Result<ServiceEndpoint> {
            anyhow::bail!("not used")
        }
        async fn resolve_rest_service(&self, _: &str) -> anyhow::Result<ServiceEndpoint> {
            anyhow::bail!("not used")
        }
        async fn list_instances(
            &self,
            _: &str,
        ) -> anyhow::Result<Vec<crate::directory::ServiceInstanceInfo>> {
            anyhow::bail!("not used")
        }
        async fn list_all_instances(
            &self,
        ) -> anyhow::Result<Vec<crate::directory::ServiceInstanceInfo>> {
            anyhow::bail!("directory unavailable")
        }
        async fn register_instance(&self, _: RegisterInstanceInfo) -> anyhow::Result<()> {
            anyhow::bail!("not used")
        }
        async fn deregister_instance(&self, gear: &str, instance_id: &str) -> anyhow::Result<()> {
            self.deregistered
                .lock()
                .push((gear.to_owned(), instance_id.to_owned()));
            Ok(())
        }
        async fn send_heartbeat(&self, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("not used")
        }
    }

    /// When the listing fails, the instance is still deregistered under its
    /// configured name.
    #[tokio::test]
    async fn a_failed_listing_falls_back_to_the_configured_name() {
        let directory = Unlistable::default();
        let crashed = Uuid::now_v7();

        deregister_instance(&directory, "calculator", crashed).await;

        assert_eq!(
            *directory.deregistered.lock(),
            [("calculator".to_owned(), crashed.to_string())]
        );
    }

    #[tokio::test]
    async fn a_given_up_child_is_reported_on_readiness() {
        let readiness = Arc::new(DependencyChecker::new());
        let observer = HostChildObserver::new(Arc::new(ClientHub::new()), Arc::clone(&readiness));

        // Without a directory the exit is only logged.
        observer.child_exited("calculator", Uuid::now_v7()).await;
        assert!(readiness.is_ready());

        observer.child_given_up("calculator", Uuid::now_v7());
        assert_eq!(readiness.failed_children(), vec!["calculator".to_owned()]);
        assert!(readiness.is_ready(), "degraded, still in rotation");
    }
}

//! Tests for [`super::RgResourceOwnershipChecker`].
//!
//! Extracted into a companion file per `cargo gears lint` rule `DE1101` (inline test
//! blocks > 100 lines must move out of the production source file).
//! The fake here is local to the checker's unit tests; the cross-gear
//! `SlowRgClient` used by service-level integration tests lives in
//! `super::test_helpers`.

use super::*;
use std::sync::Mutex;
use toolkit_canonical_errors::CanonicalError;

/// Canned answer of the fake's `has_blocking_groups`.
#[derive(Clone)]
enum FakeBehaviour {
    Answer(bool),
    Err,
    Delay(Duration),
}

/// Records the tenants it was asked about and answers as scripted.
struct FakeRgClient {
    behaviour: FakeBehaviour,
    asked: Mutex<Vec<Uuid>>,
}

impl FakeRgClient {
    fn new(behaviour: FakeBehaviour) -> Arc<Self> {
        Arc::new(Self {
            behaviour,
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl ResourceGroupTenantOwnership for FakeRgClient {
    async fn has_blocking_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        tenant_id: Uuid,
    ) -> Result<bool, CanonicalError> {
        self.asked.lock().expect("lock").push(tenant_id);
        match self.behaviour {
            FakeBehaviour::Answer(blocking) => Ok(blocking),
            FakeBehaviour::Err => Err(CanonicalError::internal("rg down").create()),
            FakeBehaviour::Delay(delay) => {
                tokio::time::sleep(delay).await;
                Ok(false)
            }
        }
    }
}

#[tokio::test]
async fn rg_checker_reports_no_blocker_when_no_group_blocks() {
    let client = FakeRgClient::new(FakeBehaviour::Answer(false));
    let checker = RgResourceOwnershipChecker::new(client.clone());
    let blocker = checker
        .find_blocker(Uuid::from_u128(0xAB))
        .await
        .expect("rg up => answer");
    assert_eq!(blocker, None);
    // The question names exactly the tenant being deleted.
    assert_eq!(*client.asked.lock().expect("lock"), [Uuid::from_u128(0xAB)]);
}

#[tokio::test]
async fn rg_checker_reports_a_group_without_naming_it() {
    let client = FakeRgClient::new(FakeBehaviour::Answer(true));
    let checker = RgResourceOwnershipChecker::new(client);
    let blocker = checker
        .find_blocker(Uuid::from_u128(0xAB))
        .await
        .expect("rg up => answer");
    // The blocker says a group remains without naming it.
    assert_eq!(blocker.as_deref(), Some("a resource group remains"));
}

#[tokio::test]
async fn rg_checker_propagates_client_failure_as_service_unavailable() {
    let checker = RgResourceOwnershipChecker::new(FakeRgClient::new(FakeBehaviour::Err));
    let err = checker
        .find_blocker(Uuid::from_u128(0xCD))
        .await
        .expect_err("rg down => err");
    assert!(matches!(err, DomainError::ServiceUnavailable { .. }));
}

#[tokio::test(start_paused = true)]
async fn rg_checker_times_out_client_probe() {
    let checker = RgResourceOwnershipChecker::with_timeout(
        FakeRgClient::new(FakeBehaviour::Delay(Duration::from_millis(50))),
        10,
    );
    let err = checker
        .find_blocker(Uuid::from_u128(0xEF))
        .await
        .expect_err("slow rg => timeout");
    assert!(matches!(err, DomainError::ServiceUnavailable { .. }));
}

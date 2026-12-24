// D-184 privacy gate on the RUNTIME capability module (reported in the privacy pass, so kept
// separate from type-mismatch cases). Neither capability exposes or accepts a raw scope.
#![allow(dead_code, unused)]
#[path = "../../../orders/src/infra/storage/entity/mod.rs"]
mod entity;
#[path = "../../../orders/src/infra/storage/sql.rs"]
mod sql;
#[path = "../../../orders/src/infra/storage/status.rs"]
mod status;
#[path = "../../../orders/src/infra/storage/repo/discovery.rs"]
mod discovery;
#[path = "../../../orders/src/config/maintenance_task.rs"]
mod maintenance_task;
use maintenance_task::MaintenanceTask;
#[path = "../../../orders/src/infra/maintenance/scope.rs"]
mod scope;
use scope::{DiscoveryScope, TargetScope};
use toolkit_security::AccessScope;

// A discovered target cannot be widened by replacing its private scope.
fn widen(existing: &TargetScope) -> TargetScope {
    TargetScope {
        scope: AccessScope::deny_all(),
        ..existing.clone()
    }
}
fn main() {}

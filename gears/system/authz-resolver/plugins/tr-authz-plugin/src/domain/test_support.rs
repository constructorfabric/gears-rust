// Created: 2026-04-29 by Constructor Tech
//! Shared test helpers for `tr-authz-plugin`, over the SDK's
//! `MockTenantResolver` (real hierarchy semantics: barriers, statuses,
//! paging, `NotFound` for an unknown tenant).

#![cfg(test)]
#![allow(dead_code)]

use std::sync::Arc;

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{TenantId, TenantInfo, TenantStatus};
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use crate::domain::service::Service;

/// An active tenant `id` under `parent`.
pub fn tenant(id: Uuid, parent: Option<Uuid>) -> TenantInfo {
    let info = TenantInfo::new(TenantId(id), format!("T-{id}"), TenantStatus::Active);
    match parent {
        Some(parent) => info.with_parent_id(TenantId(parent)),
        None => info,
    }
}

/// A mock with no tenants: every tenant is unknown (`NotFound`).
pub fn empty() -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(Vec::new()))
}

/// A mock of the one active root `id`, so a subject of it passes the
/// home-tenant check and the test reaches its own TR call.
pub fn knowing(id: Uuid) -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(vec![tenant(id, None)]))
}

/// [`knowing`], whose every `get_descendants` call fails with `Internal`.
pub fn failing_descendants(id: Uuid) -> Arc<MockTenantResolver> {
    let mock = knowing(id);
    mock.fail(
        Operation::GetDescendants,
        CanonicalError::internal("simulated TR failure").create(),
    );
    mock
}

/// The canonical `r → t1 → t2 → {t3, t4}` hierarchy.
pub fn hierarchy() -> (Vec<TenantInfo>, [Uuid; 5]) {
    let r = Uuid::now_v7();
    let t1 = Uuid::now_v7();
    let t2 = Uuid::now_v7();
    let t3 = Uuid::now_v7();
    let t4 = Uuid::now_v7();
    let tenants = vec![
        tenant(r, None),
        tenant(t1, Some(r)),
        tenant(t2, Some(t1)),
        tenant(t3, Some(t2)),
        tenant(t4, Some(t2)),
    ];
    (tenants, [r, t1, t2, t3, t4])
}

/// The canonical hierarchy wrapped in a ready-to-use `Service`, with its mock.
pub fn setup_svc_with_mock() -> (Service, Arc<MockTenantResolver>, [Uuid; 5]) {
    let (tenants, ids) = hierarchy();
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants));
    (Service::new(mock.clone()), mock, ids)
}

/// [`setup_svc`] with t3 in `status`.
pub fn setup_svc_with_t3(status: TenantStatus) -> (Service, [Uuid; 5]) {
    let (mut tenants, ids) = hierarchy();
    tenants[3].status = status;
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants));
    (Service::new(mock), ids)
}

/// The canonical hierarchy wrapped in a ready-to-use `Service`. Used by every
/// R-rule test in `service_tests`.
pub fn setup_svc() -> (Service, [Uuid; 5]) {
    let (svc, _, ids) = setup_svc_with_mock();
    (svc, ids)
}

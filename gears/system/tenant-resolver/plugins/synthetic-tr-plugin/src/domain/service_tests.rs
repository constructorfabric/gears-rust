use tenant_resolver_sdk::{TenantId, TenantStatus};
use uuid::Uuid;

use super::{Place, Service};
use crate::config::SyntheticTrPluginConfig;

const ROOT: u128 = 0x7a5e_0000_0000_4000_8000_0000_0000_0000;

fn service(tenants: u64) -> Service {
    with_partner(tenants, 0)
}

fn with_partner(tenants: u64, partner_tenants: u64) -> Service {
    Service::from_config(&SyntheticTrPluginConfig {
        vendor: "acme".to_owned(),
        priority: 1,
        root_id: Uuid::from_u128(ROOT),
        tenants,
        partner_tenants,
    })
    .expect("valid")
}

fn id(offset: u128) -> TenantId {
    TenantId(Uuid::from_u128(ROOT + offset))
}

#[test]
fn a_tenant_is_found_by_its_number() {
    let service = service(10_000);
    assert_eq!(service.place(id(0)), Some(Place::Root));
    assert_eq!(service.place(id(1)), Some(Place::Child(1)));
    assert_eq!(service.place(id(10_000)), Some(Place::Child(10_000)));
}

#[test]
fn an_id_outside_the_tree_is_no_tenant() {
    let service = service(10_000);
    assert_eq!(service.place(id(10_001)), None);
    assert_eq!(service.place(TenantId(Uuid::from_u128(ROOT - 1))), None);
    // Far above the root: more than a `u64` away.
    assert_eq!(service.place(TenantId(Uuid::from_u128(u128::MAX))), None);
    assert_eq!(service.place(TenantId(Uuid::nil())), None);
}

#[test]
fn a_child_is_an_active_tenant_under_the_root() {
    let service = service(3);
    let child = service.tenant(Place::Child(2));
    assert_eq!(child.id, id(2));
    assert_eq!(child.name, "Tenant 2");
    assert_eq!(child.status, TenantStatus::Active);
    assert_eq!(child.parent_id, Some(id(0)));
    assert!(!child.self_managed);

    let root = service.tenant(Place::Root);
    assert_eq!(root.id, id(0));
    assert_eq!(root.parent_id, None);
}

#[test]
fn a_tree_can_have_more_tenants_than_any_list() {
    // Nothing is stored for a tenant, so the count costs nothing.
    let service = service(u64::MAX);
    assert_eq!(
        service.place(id(u128::from(u64::MAX))),
        Some(Place::Child(u64::MAX))
    );
    assert_eq!(service.place(id(u128::from(u64::MAX) + 1)), None);
}

#[test]
fn the_partner_has_the_id_after_the_last_child() {
    let service = with_partner(3, 2);
    assert_eq!(service.place(id(4)), Some(Place::Partner));
    assert_eq!(service.place(id(5)), None);
    let partner = service.tenant(Place::Partner);
    assert_eq!(partner.id, id(4));
    assert_eq!(partner.parent_id, Some(id(0)));
    assert_eq!(service.tenant(Place::Child(2)).parent_id, Some(id(4)));
    assert_eq!(service.tenant(Place::Child(3)).parent_id, Some(id(0)));
}

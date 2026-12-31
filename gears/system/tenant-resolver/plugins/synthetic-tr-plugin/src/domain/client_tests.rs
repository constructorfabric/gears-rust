use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetDescendantsOptions, GetTenantsOptions, IsAncestorOptions,
    TenantId, TenantResolverError, TenantResolverPluginClient, TenantStatus,
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::Service;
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

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(Uuid::from_u128(ROOT))
        .build()
        .expect("valid")
}

fn not_found(error: &TenantResolverError, tenant: TenantId) -> bool {
    matches!(error, TenantResolverError::TenantNotFound { tenant_id } if *tenant_id == tenant)
}

#[tokio::test]
async fn a_tenant_is_served_and_an_unknown_id_is_not() {
    let service = service(3);
    let root = service.get_root_tenant(&ctx()).await.expect("root");
    assert_eq!(root.id, id(0));
    assert_eq!(service.get_tenant(&ctx(), id(0)).await.expect("root"), root);

    let child = service.get_tenant(&ctx(), id(3)).await.expect("child");
    assert_eq!(child.parent_id, Some(id(0)));

    let error = service
        .get_tenant(&ctx(), id(4))
        .await
        .expect_err("no child 4");
    assert!(not_found(&error, id(4)), "{error:?}");
}

#[tokio::test]
async fn many_tenants_are_served_once_each_and_unknown_ids_are_skipped() {
    let service = service(3);
    let found = service
        .get_tenants(
            &ctx(),
            &[id(2), id(9), id(0), id(2)],
            &GetTenantsOptions::default(),
        )
        .await
        .expect("served");
    let ids: Vec<TenantId> = found.iter().map(|tenant| tenant.id).collect();
    assert_eq!(ids, [id(2), id(0)]);

    // Every tenant is active.
    let suspended = GetTenantsOptions {
        status: vec![TenantStatus::Suspended],
    };
    let found = service
        .get_tenants(&ctx(), &[id(1), id(2)], &suspended)
        .await
        .expect("served");
    assert!(found.is_empty());
}

#[tokio::test]
async fn the_root_is_the_only_ancestor() {
    let service = service(3);
    let options = GetAncestorsOptions::default();

    let of_child = service
        .get_ancestors(&ctx(), id(2), &options)
        .await
        .expect("child");
    assert_eq!(of_child.tenant.id, id(2));
    let ancestors: Vec<TenantId> = of_child.ancestors.iter().map(|tenant| tenant.id).collect();
    assert_eq!(ancestors, [id(0)]);

    let of_root = service
        .get_ancestors(&ctx(), id(0), &options)
        .await
        .expect("root");
    assert!(of_root.ancestors.is_empty());

    let error = service
        .get_ancestors(&ctx(), id(4), &options)
        .await
        .expect_err("no child 4");
    assert!(not_found(&error, id(4)), "{error:?}");
}

#[tokio::test]
async fn the_root_has_every_child_and_a_child_has_none() {
    let service = service(10_000);
    let options = GetDescendantsOptions::default();

    let of_root = service
        .get_descendants(&ctx(), id(0), &options)
        .await
        .expect("root");
    assert_eq!(of_root.tenant.id, id(0));
    assert_eq!(of_root.descendants.len(), 10_000);
    assert_eq!(of_root.descendants[0].id, id(1));
    assert_eq!(of_root.descendants[9_999].id, id(10_000));
    assert!(
        of_root
            .descendants
            .iter()
            .all(|tenant| tenant.parent_id == Some(id(0)))
    );

    let of_child = service
        .get_descendants(&ctx(), id(7), &options)
        .await
        .expect("child");
    assert_eq!(of_child.tenant.id, id(7));
    assert!(of_child.descendants.is_empty());

    let error = service
        .get_descendants(&ctx(), id(10_001), &options)
        .await
        .expect_err("no such child");
    assert!(not_found(&error, id(10_001)), "{error:?}");
}

#[tokio::test]
async fn descendants_follow_the_depth_and_the_status_of_the_request() {
    let service = service(3);
    let depth = |max_depth| GetDescendantsOptions {
        max_depth,
        ..GetDescendantsOptions::default()
    };
    let count = |options: GetDescendantsOptions| {
        let service = &service;
        async move {
            service
                .get_descendants(&ctx(), id(0), &options)
                .await
                .expect("root")
                .descendants
                .len()
        }
    };
    assert_eq!(count(depth(Some(0))).await, 0);
    assert_eq!(count(depth(Some(1))).await, 3);
    assert_eq!(count(depth(Some(5))).await, 3);

    let suspended = GetDescendantsOptions {
        status: vec![TenantStatus::Suspended],
        ..GetDescendantsOptions::default()
    };
    assert_eq!(count(suspended).await, 0);
    // No tenant is a barrier, so the mode changes nothing.
    let ignore = GetDescendantsOptions {
        barrier_mode: BarrierMode::Ignore,
        ..GetDescendantsOptions::default()
    };
    assert_eq!(count(ignore).await, 3);
}

#[tokio::test]
async fn only_the_root_is_an_ancestor_and_only_of_a_child() {
    let service = service(3);
    let options = IsAncestorOptions::default();
    let ask = |ancestor, descendant| {
        let (service, options) = (&service, &options);
        async move {
            service
                .is_ancestor(&ctx(), ancestor, descendant, options)
                .await
        }
    };
    assert!(ask(id(0), id(2)).await.expect("known"));
    assert!(!ask(id(2), id(0)).await.expect("known"));
    assert!(!ask(id(1), id(2)).await.expect("known"));
    // A tenant is not its own ancestor.
    assert!(!ask(id(0), id(0)).await.expect("known"));
    assert!(!ask(id(2), id(2)).await.expect("known"));

    let error = ask(id(0), id(4)).await.expect_err("no child 4");
    assert!(not_found(&error, id(4)), "{error:?}");
    let error = ask(id(4), id(1)).await.expect_err("no child 4");
    assert!(not_found(&error, id(4)), "{error:?}");
}

#[tokio::test]
async fn a_partner_is_between_the_root_and_the_first_children() {
    // Children 1 and 2 are under the partner, children 3 to 5 under the root.
    let service = with_partner(5, 2);
    let partner = id(6);
    let ids = |tenants: &[tenant_resolver_sdk::TenantRef]| -> Vec<TenantId> {
        tenants.iter().map(|tenant| tenant.id).collect()
    };

    let options = GetAncestorsOptions::default();
    for (tenant, expected) in [
        (id(2), vec![partner, id(0)]),
        (id(3), vec![id(0)]),
        (partner, vec![id(0)]),
    ] {
        let found = service
            .get_ancestors(&ctx(), tenant, &options)
            .await
            .expect("known");
        assert_eq!(ids(&found.ancestors), expected);
    }

    for (tenant, max_depth, expected) in [
        (partner, None, vec![id(1), id(2)]),
        (partner, Some(0), vec![]),
        (id(1), None, vec![]),
        (id(0), Some(1), vec![partner, id(3), id(4), id(5)]),
        (
            id(0),
            None,
            vec![partner, id(1), id(2), id(3), id(4), id(5)],
        ),
    ] {
        let options = GetDescendantsOptions {
            max_depth,
            ..GetDescendantsOptions::default()
        };
        let found = service
            .get_descendants(&ctx(), tenant, &options)
            .await
            .expect("known");
        assert_eq!(ids(&found.descendants), expected);
    }

    let options = IsAncestorOptions::default();
    for (ancestor, descendant, expected) in [
        (partner, id(2), true),
        (id(0), id(2), true),
        (id(0), partner, true),
        (partner, id(3), false),
        (id(2), partner, false),
    ] {
        let found = service
            .is_ancestor(&ctx(), ancestor, descendant, &options)
            .await
            .expect("known");
        assert_eq!(found, expected);
    }
}

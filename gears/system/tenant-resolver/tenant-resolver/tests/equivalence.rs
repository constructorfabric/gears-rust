//! Local and REST answer alike (tenant-resolver DESIGN §3.8): on one tree, the resolver's
//! in-process client, the fixed-endpoint client and the directory-resolving client return
//! the same values, and refuse with the same category naming the same tenant.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod remote_fixture;

use std::fmt::Debug;
use std::sync::Arc;

use remote_fixture::{Directory, dedicated, fixed, resolving, tid, tree};
use tenant_resolver_sdk::error::not_found_tenant_id;
use tenant_resolver_sdk::{
    BarrierMode, DescendantsCursor, GetAncestorsOptions, GetDescendantsOptions,
    GetRootTenantOptions, GetTenantOptions, GetTenantsRequest, IsAncestorOptions,
    PlatformTenantResolverApi, TenantStatus,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

/// What a caller can rely on in an answer: the value, or the category and the tenant a
/// refusal names. Texts differ by design: the REST clients never carry peer text.
#[derive(Debug, PartialEq)]
enum Outcome<T> {
    Value(T),
    Refused(&'static str, Option<tenant_resolver_sdk::TenantId>),
}

fn outcome<T>(result: Result<T, CanonicalError>) -> Outcome<T> {
    match result {
        Ok(value) => Outcome::Value(value),
        Err(err) => Outcome::Refused(err.gts_type(), not_found_tenant_id(&err)),
    }
}

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn same<T: PartialEq + Debug>(name: &str, answers: [Outcome<T>; 3]) {
    let [local, fixed, resolving] = answers;
    assert_eq!(fixed, local, "{name}: fixed vs local");
    assert_eq!(resolving, local, "{name}: resolving vs local");
}

#[tokio::test(flavor = "multi_thread")]
async fn local_and_rest_answer_alike() {
    let directory = Arc::new(Directory::default());
    let resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let clients: [Arc<dyn PlatformTenantResolverApi>; 3] = [
        resolver.local(),
        fixed(resolver.base_url()),
        resolving(&directory),
    ];
    let missing = tid(99);

    for id in [tid(1), tid(3), tid(4), missing] {
        let mut answers = Vec::new();
        for api in &clients {
            answers.push(outcome(
                api.get_tenant(ctx(), id, GetTenantOptions::new()).await,
            ));
        }
        same(&format!("get_tenant {id}"), answers.try_into().unwrap());
    }

    let mut answers = Vec::new();
    for api in &clients {
        answers.push(outcome(
            api.get_root_tenant(ctx(), GetRootTenantOptions::new())
                .await,
        ));
    }
    same("get_root_tenant", answers.try_into().unwrap());

    for req in [
        GetTenantsRequest::new(vec![tid(4), missing, tid(2)]),
        GetTenantsRequest::new(vec![tid(4), tid(2)]).with_status([TenantStatus::Active]),
        GetTenantsRequest::new(vec![tid(1)])
            .with_status([TenantStatus::Active, TenantStatus::Active]),
    ] {
        let mut answers = Vec::new();
        for api in &clients {
            answers.push(outcome(api.get_tenants(ctx(), req.clone()).await));
        }
        same(&format!("get_tenants {req:?}"), answers.try_into().unwrap());
    }

    for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        for id in [tid(3), missing] {
            let options = GetAncestorsOptions::new().with_barrier_mode(mode);
            let mut answers = Vec::new();
            for api in &clients {
                answers.push(outcome(api.get_ancestors(ctx(), id, options.clone()).await));
            }
            same(
                &format!("get_ancestors {id} {mode:?}"),
                answers.try_into().unwrap(),
            );
        }
        for (ancestor, descendant) in [(tid(1), tid(3)), (tid(3), tid(1)), (tid(1), missing)] {
            let options = IsAncestorOptions::new().with_barrier_mode(mode);
            let mut answers = Vec::new();
            for api in &clients {
                answers.push(outcome(
                    api.is_ancestor(ctx(), ancestor, descendant, options.clone())
                        .await,
                ));
            }
            same(
                &format!("is_ancestor {ancestor} {descendant} {mode:?}"),
                answers.try_into().unwrap(),
            );
        }
    }

    for options in [
        GetDescendantsOptions::new(),
        GetDescendantsOptions::new()
            .with_status([TenantStatus::Active])
            .with_max_depth(1),
        GetDescendantsOptions::new().with_limit(1),
        GetDescendantsOptions::new().with_limit(0),
        GetDescendantsOptions::new().with_cursor(DescendantsCursor::from_token("garbage")),
    ] {
        let mut answers = Vec::new();
        for api in &clients {
            answers.push(outcome(
                api.get_descendants(ctx(), tid(1), options.clone()).await,
            ));
        }
        same(
            &format!("get_descendants {options:?}"),
            answers.try_into().unwrap(),
        );
    }
}

/// A page cursor one client issued is honoured by the others: paging is the
/// resolver's, not the transport's.
#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_from_one_client_continues_on_another() {
    let directory = Arc::new(Directory::default());
    let resolver = dedicated(Arc::new(tree(1)), &directory).await;
    let options = GetDescendantsOptions::new().with_limit(1);

    let first = resolver
        .local()
        .get_descendants(ctx(), tid(1), options.clone())
        .await
        .unwrap();
    let cursor = first
        .page_info
        .next_cursor
        .clone()
        .expect("more than one page");
    let local = resolver
        .local()
        .get_descendants(ctx(), tid(1), options.clone().with_cursor(cursor.clone()))
        .await
        .unwrap();
    let remote = fixed(resolver.base_url())
        .get_descendants(ctx(), tid(1), options.with_cursor(cursor))
        .await
        .unwrap();

    assert_eq!(remote, local);
}

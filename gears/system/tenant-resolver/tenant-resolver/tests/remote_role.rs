//! Only the dedicated resolver (`rest.enabled`) appears in the shared directory. A
//! consumer without a local resolver reaches it there (DESIGN §3.8).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod remote_fixture;

use std::sync::Arc;

use async_trait::async_trait;
use remote_fixture::{Directory, consumer, dedicated, embedded, tid, tree};
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
    TenantResolverPluginBackend,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_dedicated_resolver_is_listed_and_reached() {
    let directory = Arc::new(Directory::default());
    // Different trees: an answer says which resolver gave it.
    let embedded = embedded(Arc::new(tree(100)), &directory).await;
    let dedicated = dedicated(Arc::new(tree(1)), &directory).await;
    // Presence is registered by a spawned task: give a wrongly advertised
    // embedded instance the time a dedicated one needs to show up.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let listed: Vec<_> = directory
        .listed()
        .iter()
        .map(|uri| uri.trim_end_matches('/').to_owned())
        .collect();
    assert_eq!(listed, [dedicated.base_url()]);
    assert_eq!(
        directory.endpoint_of(&embedded.instance_id),
        None,
        "the embedded resolver, ready and serving, registers nothing"
    );
    // The embedded one is up all the same: its own clients answer.
    let own = embedded
        .local()
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(own.tenant.id, tid(100));

    let consumer = consumer(&directory).await;
    let root = consumer
        .api
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(root.tenant.id, tid(1), "the dedicated resolver answers");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_with_no_matching_vendor_is_listed_but_returns_503_on_first_use() {
    let directory = Arc::new(Directory::default());
    let resolver =
        remote_fixture::dedicated_for_vendor(Arc::new(tree(1)), &directory, "missing-vendor").await;
    let reply = remote_fixture::get(
        resolver.base_url(),
        "/root-tenant",
        remote_fixture::Credentials::Token(remote_fixture::INTERNAL_TOKEN),
    )
    .await;
    assert!(reply.is_problem(503), "status {}", reply.status);
    assert!(!reply.mentions("missing-vendor"));
}

/// A plugin that cannot serve.
struct Unavailable;

fn unavailable() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("plugin-internal-detail")
        .create()
}

#[async_trait]
impl TenantResolverPluginBackend for Unavailable {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        Err(unavailable())
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        Err(unavailable())
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        Err(unavailable())
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        Err(unavailable())
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        Err(unavailable())
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: TenantId,
        _: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        Err(unavailable())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_failure_reaches_the_consumer_as_unavailable() {
    let directory = Arc::new(Directory::default());
    let _dedicated = dedicated(Arc::new(Unavailable), &directory).await;
    let consumer = consumer(&directory).await;

    let err = consumer
        .api
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert!(!format!("{err:?}").contains("plugin-internal-detail"));
}

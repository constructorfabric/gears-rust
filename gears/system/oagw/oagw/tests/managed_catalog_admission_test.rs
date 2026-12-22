#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The OAGW catalog as managed registry entities (T38b OAGW slice).
//!
//! Admits the manifest the runtime publishes for OAGW through the real local
//! client and database/outbox admission. A separate publisher then registers
//! an upstream and a route under the schemas owned by OAGW.

use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit_gts::gts_id;
use toolkit_security::PlatformSecurityContext;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{
    GtsId, GtsIdPattern, LifecycleStatus, ListEntitiesRequest, PlatformTypesRegistryApiExt,
    PublisherContext,
};

use oagw::OutboundApiGatewayGear;

struct NoConfig;

impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        None
    }
}

/// The documents the runtime publishes for OAGW before its `init`.
fn oagw_manifest() -> GtsManifest {
    OutboundApiGatewayGear::default()
        .descriptor()
        .build_gts_manifest(&NoConfig)
        .expect("the OAGW manifest builds")
}

/// `"type <id>"` / `"instance <id>"` of every active OAGW entity, sorted.
async fn active_oagw_ids(registry: &TestRegistry) -> Vec<String> {
    let api = registry.platform();
    let ctx = PlatformSecurityContext::outbound_marker();
    let query =
        || ListEntitiesRequest::matching(GtsIdPattern::try_new("gts.cf.core.oagw.*").unwrap());
    let types = api
        .list_type_schemas(&ctx, query())
        .await
        .expect("list types");
    let instances = api
        .list_instances(&ctx, query())
        .await
        .expect("list instances");
    let mut ids: Vec<String> = types
        .iter()
        .filter(|t| t.lifecycle_status == LifecycleStatus::Active)
        .map(|t| format!("type {}", t.type_id.as_ref()))
        .chain(
            instances
                .iter()
                .filter(|i| i.lifecycle_status == LifecycleStatus::Active)
                .map(|i| format!("instance {}", i.id.as_ref())),
        )
        .collect();
    ids.sort();
    ids
}

/// Every Type Schema and Instance OAGW publishes is admitted and active.
#[tokio::test]
async fn the_oagw_manifest_is_admitted() {
    let registry = TestRegistry::new(&[]).await.expect("empty registry");
    let manifest = oagw_manifest();
    assert_eq!(
        manifest.documents().len(),
        23,
        "7 Type Schemas and 16 Instances"
    );

    registry
        .publish_manifest(&manifest)
        .await
        .expect("the OAGW catalog admits");

    let mut expected: Vec<String> = manifest
        .documents()
        .iter()
        .map(|(id, _)| {
            let kind = if id.is_type() { "type" } else { "instance" };
            format!("{kind} {}", id.as_ref())
        })
        .collect();
    expected.sort();
    assert_eq!(active_oagw_ids(&registry).await, expected);
}

/// The upstream and route schemas stay open: an instance carrying OAGW's
/// payload fields is admitted under a named (non-UUID) identifier.
#[tokio::test]
async fn upstream_and_route_payloads_admit_under_the_published_schemas() {
    let registry = TestRegistry::new(&[]).await.expect("empty registry");
    registry
        .publish_manifest(&oagw_manifest())
        .await
        .expect("the OAGW catalog admits");
    let upstream = gts_id!("cf.core.oagw.upstream.v1~cf.test.oagw.models.v1");
    let route = gts_id!("cf.core.oagw.route.v1~cf.test.oagw.models.v1");

    registry.publish(
        PublisherContext { name: "oagw-managed-catalog-test".to_owned(), version: "0.1.0".parse().unwrap() },
        &[
            (
                GtsId::try_new(upstream).unwrap(),
                json!({
                    "id": upstream,
                    "server": { "endpoints": [{ "host": "127.0.0.1", "port": 8080, "scheme": "http" }] },
                    "protocol": gts_id!("cf.core.oagw.protocol.v1~cf.core.oagw.http.v1"),
                    "alias": "models",
                    "tags": ["test"]
                }),
            ),
            (
                GtsId::try_new(route).unwrap(),
                json!({
                    "id": route,
                    "upstream_id": upstream,
                    "match": { "http": { "methods": ["GET"], "path": "/v1/models" } }
                }),
            ),
        ],
    )
    .await
    .expect("upstream and route instances admit");
}

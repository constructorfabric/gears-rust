//! The generated platform routes give a root group an explicit
//! `"parent_id": null`; the models themselves leave the key out. Both JSON forms
//! are public, so each is compared as text.

#![cfg(feature = "rest-server")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use cf_gears_resource_group_sdk as resource_group_sdk;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use resource_group_sdk::rest::register_platform_resource_group_read_api_rest_routes;
use resource_group_sdk::{
    GroupHierarchy, GroupHierarchyWithDepth, PlatformResourceGroupReadApi, ResourceGroup,
    ResourceGroupMembership, ResourceGroupWithDepth,
};
use toolkit::api::OpenApiRegistryImpl;
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::PlatformSecurityContext;
use tower::ServiceExt as _;
use uuid::Uuid;

const ID: &str = "00000000-0000-0000-0000-000000000000";

fn root() -> ResourceGroup {
    ResourceGroup {
        id: Uuid::nil(),
        code: "t".to_owned(),
        name: "Root".to_owned(),
        hierarchy: GroupHierarchy {
            parent_id: None,
            tenant_id: Uuid::nil(),
        },
        metadata: None,
    }
}

fn root_with_depth() -> ResourceGroupWithDepth {
    ResourceGroupWithDepth {
        id: Uuid::nil(),
        code: "t".to_owned(),
        name: "Root".to_owned(),
        hierarchy: GroupHierarchyWithDepth {
            parent_id: None,
            tenant_id: Uuid::nil(),
            depth: 0,
        },
        metadata: Some(serde_json::json!({"k": 1})),
    }
}

fn page<T>(item: T) -> Page<T> {
    let mut page = Page::empty(5);
    page.items.push(item);
    page
}

/// Every group read returns the root group.
struct Fake;

#[async_trait]
impl PlatformResourceGroupReadApi for Fake {
    async fn get_group_descendants(
        &self,
        _ctx: &PlatformSecurityContext,
        _group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        Ok(page(root_with_depth()))
    }
    async fn get_group_ancestors(
        &self,
        _ctx: &PlatformSecurityContext,
        _group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        Ok(page(root_with_depth()))
    }
    async fn list_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError> {
        Ok(page(root()))
    }
    async fn get_group(
        &self,
        _ctx: &PlatformSecurityContext,
        _group_id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError> {
        Ok(root())
    }
    async fn list_memberships(
        &self,
        _ctx: &PlatformSecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
        Ok(Page::empty(5))
    }
}

async fn get(path: &str) -> String {
    let app = register_platform_resource_group_read_api_rest_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::new(Fake),
    );
    let request = Request::builder()
        .uri(format!("/resource-group/v1/platform{path}"))
        .extension(PlatformSecurityContext::outbound_marker())
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn a_root_group_has_a_null_parent_on_every_platform_route() {
    let group = format!(
        r#"{{"id":"{ID}","type":"t","name":"Root","hierarchy":{{"parent_id":null,"tenant_id":"{ID}"}}}}"#
    );
    let with_depth = format!(
        r#"{{"id":"{ID}","type":"t","name":"Root","hierarchy":{{"parent_id":null,"tenant_id":"{ID}","depth":0}},"metadata":{{"k":1}}}}"#
    );
    let page = |item: &str| {
        format!(
            r#"{{"items":[{item}],"page_info":{{"next_cursor":null,"prev_cursor":null,"limit":5}}}}"#
        )
    };

    assert_eq!(get(&format!("/groups/{ID}")).await, group);
    assert_eq!(get("/groups").await, page(&group));
    for walk in ["descendants", "ancestors"] {
        let body = get(&format!("/groups/{ID}/{walk}")).await;
        assert_eq!(body, page(&with_depth), "{walk}");
    }
}

#[test]
fn a_root_group_has_no_parent_key_in_the_sdk() {
    assert_eq!(
        serde_json::to_string(&root()).unwrap(),
        format!(r#"{{"id":"{ID}","type":"t","name":"Root","hierarchy":{{"tenant_id":"{ID}"}}}}"#)
    );
    assert_eq!(
        serde_json::to_string(&root_with_depth()).unwrap(),
        format!(
            r#"{{"id":"{ID}","type":"t","name":"Root","hierarchy":{{"tenant_id":"{ID}","depth":0}},"metadata":{{"k":1}}}}"#
        )
    );
}

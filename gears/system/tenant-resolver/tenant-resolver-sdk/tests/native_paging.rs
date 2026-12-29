//! A plugin whose source pages `get_descendants` itself, written against the
//! public surface only: it passes the conformance suite, and its pages and
//! cursors are those of `paginate`.

#![cfg(feature = "test-util")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tenant_resolver_sdk::testing::{TenantTree, conformance};
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    GetDescendantsPage, GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions,
    GetTenantResponse, GetTenantsRequest, GetTenantsResponse, IsAncestorOptions,
    IsAncestorResponse, TenantId, TenantInfo, TenantRef, TenantResolverPluginBackend, TenantStatus,
    cursor_after, matches_status, paginate, resume_path, validate_descendants_options,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

/// A tenant as the source stores it: with its path from the top of its tree
/// and, beside each id of that path, whether that tenant is a barrier.
struct Row {
    path: Vec<TenantId>,
    barriers: Vec<bool>,
    tenant: TenantRef,
}

/// A source that keeps its tenants ordered by path, as a table with a
/// materialized path and an index on it does. A page is one seek to the
/// position of the cursor and a scan of `limit + 1` eligible rows; nothing
/// before the cursor is read.
struct PathIndexed {
    tree: TenantTree,
    rows: Vec<Row>,
}

impl PathIndexed {
    fn new(tenants: Vec<TenantInfo>) -> Self {
        let by_id: HashMap<TenantId, &TenantInfo> = tenants.iter().map(|t| (t.id, t)).collect();
        let mut rows: Vec<Row> = tenants
            .iter()
            .map(|tenant| {
                let mut chain = vec![tenant];
                while let Some(parent) = chain
                    .last()
                    .and_then(|t| t.parent_id)
                    .and_then(|id| by_id.get(&id))
                    .filter(|_| chain.len() <= tenants.len())
                {
                    chain.push(parent);
                }
                chain.reverse();
                Row {
                    path: chain.iter().map(|t| t.id).collect(),
                    barriers: chain.iter().map(|t| t.self_managed).collect(),
                    tenant: TenantRef::from(tenant),
                }
            })
            .collect();
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        Self {
            tree: TenantTree::new(tenants),
            rows,
        }
    }
}

#[async_trait]
impl TenantResolverPluginBackend for PathIndexed {
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        TenantResolverPluginBackend::get_tenant(&self.tree, ctx, id, options).await
    }

    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        TenantResolverPluginBackend::get_root_tenant(&self.tree, ctx, options).await
    }

    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        TenantResolverPluginBackend::get_tenants(&self.tree, ctx, req).await
    }

    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        TenantResolverPluginBackend::get_ancestors(&self.tree, ctx, id, options).await
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        validate_descendants_options(id, &options)?;
        let start = TenantRef::from(self.tree.get_tenant(id)?.tenant);
        let Some(start_path) = self.rows.iter().find(|row| row.tenant.id == id) else {
            return Ok(GetDescendantsPage::new(
                start,
                Vec::new(),
                None,
                options.limit(),
            ));
        };
        let start_path = &start_path.path;
        let below = start_path.len();

        // The seek: the first row after the starting tenant, or after the
        // path of the cursor.
        let mut position = start_path.clone();
        position.extend(resume_path(id, &options)?.unwrap_or_default());
        let from = self.rows.partition_point(|row| row.path <= position);

        // The scan: the subtree is a contiguous range of the index.
        let respect = options.barrier_mode() == BarrierMode::Respect;
        let mut eligible = self.rows[from..]
            .iter()
            .take_while(|row| row.path.starts_with(start_path))
            .filter(|row| {
                let depth = row.path.len() - below;
                options.max_depth().is_none_or(|max| depth <= max as usize)
                    && !(respect && row.barriers[below..].contains(&true))
                    && matches_status(&row.tenant, options.status())
            });
        let page: Vec<&Row> = eligible.by_ref().take(options.limit() as usize).collect();
        let next_cursor = match (page.last(), eligible.next()) {
            (Some(last), Some(_)) => Some(cursor_after(id, &options, &last.path[below..])?),
            _ => None,
        };
        let descendants = page.into_iter().map(|row| row.tenant.clone()).collect();
        Ok(GetDescendantsPage::new(
            start,
            descendants,
            next_cursor,
            options.limit(),
        ))
    }

    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        TenantResolverPluginBackend::is_ancestor(
            &self.tree,
            ctx,
            ancestor_id,
            descendant_id,
            options,
        )
        .await
    }
}

async fn build(tenants: Vec<TenantInfo>) -> Arc<dyn TenantResolverPluginBackend> {
    Arc::new(PathIndexed::new(tenants))
}

#[tokio::test]
async fn a_source_that_pages_itself_passes_the_common_suite() {
    conformance::common(build, None).await;
}

#[tokio::test]
async fn a_source_that_pages_itself_passes_the_hierarchy_suite() {
    conformance::hierarchy(build, None).await;
}

/// Page by page, the source answers what `paginate` answers over the loaded
/// subtree, cursors included: a consumer's drain and a resolver in front of
/// either cannot tell them apart.
#[tokio::test]
async fn its_pages_and_cursors_are_those_of_paginate() {
    let tenants = conformance::hierarchy_tenants(None);
    let source = PathIndexed::new(tenants.clone());
    let loaded: Vec<TenantRef> = tenants.iter().map(TenantRef::from).collect();
    let queries = [
        GetDescendantsOptions::new(),
        GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        GetDescendantsOptions::new().with_status([TenantStatus::Active]),
        GetDescendantsOptions::new().with_max_depth(1),
        GetDescendantsOptions::new()
            .with_barrier_mode(BarrierMode::Ignore)
            .with_status([TenantStatus::Suspended, TenantStatus::Deleted])
            .with_max_depth(2),
    ];

    let mut pages_with_a_cursor = 0;
    for start in tenants.iter().map(TenantRef::from) {
        for query in &queries {
            for limit in 1..=4 {
                let mut options = query.clone().with_limit(limit);
                loop {
                    let at = format!("{:?}, {options:?}", start.id);
                    let expected = paginate(start.clone(), loaded.clone(), &options).expect(&at);
                    let page = source
                        .get_descendants(
                            PlatformSecurityContext::outbound_marker(),
                            start.id,
                            options.clone(),
                        )
                        .await
                        .expect(&at);
                    assert_eq!(page, expected, "{at}");
                    let Some(cursor) = page.page_info.next_cursor else {
                        break;
                    };
                    pages_with_a_cursor += 1;
                    options = options.with_cursor(cursor);
                }
            }
        }
    }
    assert!(
        pages_with_a_cursor > 10,
        "the walks had several pages: {pages_with_a_cursor}"
    );
}

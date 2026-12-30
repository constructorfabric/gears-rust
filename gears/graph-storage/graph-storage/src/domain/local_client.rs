//! In-process adapter over the domain services, registered in `ClientHub`.
//!
//! Same admission, same authorization, same error taxonomy as REST: every
//! call goes through the identical `GraphServices` methods, and failures
//! render through the identical `DomainError -> CanonicalError` mapping.

use std::sync::Arc;

use async_trait::async_trait;
use graph_storage_sdk::GraphStorageClientV1;
use graph_storage_sdk::models::{
    DeleteEdgeOptions, DeleteOutcome, EdgeKey, EdgeRef, EdgeTraversalResponse, EdgeView,
    EdgesAmongRequest, GraphRevision, GtsTypeId, IngestOutcome, IngestRequest, NeighborhoodRequest,
    NodeCount, NodeEdgesRequest, NodeKey, NodeRow, NodeView, OffboardRequest, Page, RegisteredType,
    SearchRequest, SearchResponse, TenantOffboarding, TraversalResponse, TraverseRequest,
    TypeQuery, TypeRecord, TypeRegistration, TypeRegistrationOptions,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use uuid::Uuid;

use crate::domain::authz::Call;
use crate::domain::service::GraphServices;

#[domain_model]
pub struct GraphStorageLocalClient {
    services: Arc<GraphServices>,
    /// The tenant every call is about, when `in_tenant` named one.
    tenant: Option<Uuid>,
}

impl GraphStorageLocalClient {
    #[must_use]
    pub fn new(services: Arc<GraphServices>) -> Self {
        Self {
            services,
            tenant: None,
        }
    }

    /// An offboarding call on a client scoped with `in_tenant` must be
    /// about the scoped tenant.
    fn same_tenant(&self, tenant: Uuid) -> Result<(), CanonicalError> {
        match self.tenant {
            Some(scoped) if scoped != tenant => Err(crate::domain::error::DomainError::invalid(
                "this client is scoped to another tenant than the one named",
            )
            .into()),
            _ => Ok(()),
        }
    }

    fn call<'a>(&self, ctx: &'a SecurityContext) -> Call<'a> {
        Call {
            ctx,
            tenant: self.tenant,
        }
    }
}

#[async_trait]
impl GraphStorageClientV1 for GraphStorageLocalClient {
    async fn register_types_with(
        &self,
        ctx: &SecurityContext,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, CanonicalError> {
        self.services
            .register_types_with(self.call(ctx), batch, options)
            .await
            .map_err(Into::into)
    }

    async fn get_type(
        &self,
        ctx: &SecurityContext,
        type_id: &GtsTypeId,
    ) -> Result<TypeRecord, CanonicalError> {
        self.services
            .get_type(self.call(ctx), type_id)
            .await
            .map_err(Into::into)
    }

    async fn list_types(
        &self,
        ctx: &SecurityContext,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, CanonicalError> {
        self.services
            .list_types(self.call(ctx), query)
            .await
            .map_err(Into::into)
    }

    async fn ingest(
        &self,
        ctx: &SecurityContext,
        request: IngestRequest,
    ) -> Result<IngestOutcome, CanonicalError> {
        self.services
            .ingest(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn delete_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
    ) -> Result<DeleteOutcome, CanonicalError> {
        self.services
            .delete_node(self.call(ctx), node_key)
            .await
            .map_err(Into::into)
    }

    async fn delete_edge(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
    ) -> Result<DeleteOutcome, CanonicalError> {
        self.services
            .delete_edge(self.call(ctx), edge_key, DeleteEdgeOptions::default())
            .await
            .map_err(Into::into)
    }

    async fn delete_edge_with(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
        options: DeleteEdgeOptions,
    ) -> Result<DeleteOutcome, CanonicalError> {
        self.services
            .delete_edge(self.call(ctx), edge_key, options)
            .await
            .map_err(Into::into)
    }

    async fn register_types_each(
        &self,
        ctx: &SecurityContext,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<graph_storage_sdk::models::TypeRegistrationReport, CanonicalError> {
        self.services
            .register_types_each(self.call(ctx), batch, options)
            .await
            .map_err(Into::into)
    }

    async fn purge_scope(
        &self,
        ctx: &SecurityContext,
        request: graph_storage_sdk::models::PurgeScopeRequest,
    ) -> Result<graph_storage_sdk::models::PurgeScopeOutcome, CanonicalError> {
        self.services
            .purge_scope(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn get_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
        adjacency_limit: Option<u32>,
    ) -> Result<NodeView, CanonicalError> {
        self.services
            .get_node(self.call(ctx), node_key, adjacency_limit)
            .await
            .map_err(Into::into)
    }

    async fn get_nodes(
        &self,
        ctx: &SecurityContext,
        node_keys: &[NodeKey],
    ) -> Result<graph_storage_sdk::models::NodeBatch, CanonicalError> {
        self.services
            .get_nodes(self.call(ctx), node_keys)
            .await
            .map_err(Into::into)
    }

    async fn get_edge(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
    ) -> Result<EdgeView, CanonicalError> {
        self.services
            .get_edge(self.call(ctx), edge_key)
            .await
            .map_err(Into::into)
    }

    async fn list_edges_among(
        &self,
        ctx: &SecurityContext,
        request: EdgesAmongRequest,
    ) -> Result<Page<EdgeRef>, CanonicalError> {
        self.services
            .list_edges_among(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn traverse_edges(
        &self,
        ctx: &SecurityContext,
        request: TraverseRequest,
    ) -> Result<EdgeTraversalResponse, CanonicalError> {
        self.services
            .traverse_edges(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn list_node_edges(
        &self,
        ctx: &SecurityContext,
        request: NodeEdgesRequest,
    ) -> Result<Page<EdgeView>, CanonicalError> {
        self.services
            .list_node_edges(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn project_nodes(
        &self,
        ctx: &SecurityContext,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<NodeRow>, CanonicalError> {
        self.services
            .project_nodes(self.call(ctx), type_patterns, query)
            .await
            .map_err(Into::into)
    }

    async fn count_nodes(
        &self,
        ctx: &SecurityContext,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<NodeCount, CanonicalError> {
        self.services
            .count_nodes(self.call(ctx), type_patterns, query)
            .await
            .map_err(Into::into)
    }

    async fn search(
        &self,
        ctx: &SecurityContext,
        request: SearchRequest,
    ) -> Result<SearchResponse, CanonicalError> {
        self.services
            .search(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn traverse(
        &self,
        ctx: &SecurityContext,
        request: TraverseRequest,
    ) -> Result<TraversalResponse, CanonicalError> {
        self.services
            .traverse(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn neighborhood(
        &self,
        ctx: &SecurityContext,
        request: NeighborhoodRequest,
    ) -> Result<TraversalResponse, CanonicalError> {
        self.services
            .neighborhood(self.call(ctx), request)
            .await
            .map_err(Into::into)
    }

    async fn revision(&self, ctx: &SecurityContext) -> Result<GraphRevision, CanonicalError> {
        self.services
            .revision(self.call(ctx))
            .await
            .map_err(Into::into)
    }

    async fn purge_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
        options: graph_storage_sdk::models::PurgeOptions,
    ) -> Result<graph_storage_sdk::models::PurgeOutcome, CanonicalError> {
        self.services
            .purge_node(self.call(ctx), node_key, options)
            .await
            .map_err(Into::into)
    }

    /// The tenant is the argument; a client scoped to another tenant
    /// refuses rather than pick one of the two.
    async fn offboard_tenant(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        request: OffboardRequest,
    ) -> Result<TenantOffboarding, CanonicalError> {
        self.same_tenant(tenant)?;
        self.services
            .offboard_tenant(ctx, tenant, request)
            .await
            .map_err(Into::into)
    }

    async fn tenant_offboarding(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
    ) -> Result<TenantOffboarding, CanonicalError> {
        self.same_tenant(tenant)?;
        self.services
            .tenant_offboarding(ctx, tenant)
            .await
            .map_err(Into::into)
    }

    fn in_tenant(&self, tenant: Uuid) -> Arc<dyn GraphStorageClientV1> {
        Arc::new(Self {
            services: Arc::clone(&self.services),
            tenant: Some(tenant),
        })
    }
}

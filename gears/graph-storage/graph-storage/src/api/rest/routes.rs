//! Route registration: one chain per endpoint, describing the route, its
//! `OpenAPI` schema, authentication, and every Problem status its runtime can
//! actually produce — so a generated client or gateway sees every failure it
//! may observe, not a generic set.

use std::sync::Arc;

use axum::{Extension, Router};
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{
    CORE_GLOBAL_BASE_LICENSE_FEATURE, LicenseFeature, OperationBuilder, OperationBuilderODataExt,
};

use crate::api::rest::{dto, handlers};
use crate::domain::service::GraphServices;

const API_TAG: &str = "Graph Storage";
const BASE: &str = "/graph-storage/v1";

/// The `?tenant=` every route but readiness takes (gears-rust #5623).
const TENANT_PARAM: &str = "The tenant (UUID) the call is about. Absent, the caller's own \
     tenant. Present, the policy decides whether the caller may act there, and a call it \
     refuses is answered 404, as for an unknown tenant; a granted call reads and writes that \
     tenant's rows alone";

pub(crate) struct License;

impl AsRef<str> for License {
    fn as_ref(&self) -> &'static str {
        CORE_GLOBAL_BASE_LICENSE_FEATURE
    }
}

impl LicenseFeature for License {}

/// Register every REST route of the gear.
pub fn register_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    services: Arc<GraphServices>,
) -> Router {
    let router = ontology_routes(router, openapi);
    let router = write_routes(router, openapi);
    let router = register_each_route(router, openapi);
    let router = purge_scope_route(router, openapi);
    let router = read_routes(router, openapi);
    let router = query_routes(router, openapi);
    let router = offboarding_routes(router, openapi);
    router.layer(Extension(services))
}

/// Tenant offboarding: starting it, and asking whether it finished.
fn offboarding_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    let router = OperationBuilder::post(format!("{BASE}/tenants/{{tenant_id}}/offboarding"))
        .operation_id("graph_storage.offboard_tenant")
        .summary("Remove everything this gear holds for a deleted tenant")
        .description(
            "Accepted only for a tenant the platform has marked deleted, and only \
             with the `offboard` permission granted for that tenant. The first \
             call fences the tenant -- every other operation for it answers \
             `failed_precondition` / `TENANT_FENCED` -- and the gear removes \
             its rows in the background. Answers the record as it stands; a \
             repeated call is safe. It cannot be undone",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("tenant_id", "The tenant to offboard")
        .json_request::<dto::GraphOffboardRequest>(openapi, "The deletion generation, if any")
        .handler(handlers::offboard_tenant)
        .json_response_with_schema::<dto::GraphTenantOffboardingDto>(
            openapi,
            http::StatusCode::ACCEPTED,
            "The tenant is fenced; its deletion runs or has finished",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    OperationBuilder::get(format!("{BASE}/tenants/{{tenant_id}}/offboarding"))
        .operation_id("graph_storage.tenant_offboarding")
        .summary("A tenant's offboarding: whether its deletion has finished")
        .description(
            "Same permission as starting it. Not found when the tenant was never \
             offboarded, exactly as when the caller may not ask",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("tenant_id", "The offboarded tenant")
        .handler(handlers::tenant_offboarding)
        .json_response_with_schema::<dto::GraphTenantOffboardingDto>(
            openapi,
            http::StatusCode::OK,
            "The offboarding record",
        )
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// Type registration and lookup.
fn ontology_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    let router = OperationBuilder::post(format!("{BASE}/types"))
        .operation_id("graph_storage.register_types")
        .summary("Register a type batch, atomically")
        .description(
            "Registers GTS node, edge and attribute types. A byte-identical \
             re-registration converges. A different schema under a registered \
             identifier is a conflict by default; with \
             `options.on_existing: \"update\"` it is admitted when it is \
             backward compatible (types-registry ADR-0003, computed by GTS \
             OP#8) and, with `options.revalidate`, also when every stored row \
             of the type still validates against it. Anything else is refused \
             naming the offending schema locations",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphRegisterTypesRequest>(openapi, "Types to register")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::register_types)
        // An array response is emitted inline: registering `Vec<T>` as a
        // component would name it `Vec`, which every other array resolves to.
        .json_array_response_with_schema::<dto::GraphRegisteredTypeDto>(
            openapi,
            http::StatusCode::OK,
            "The registered types, each with its chain-resolved traits and what \
             this call did to it",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::post(format!("{BASE}/types/compatibility"))
        .operation_id("graph_storage.type_compatibility")
        .summary("What changing these types would cost: a dry run")
        .description(
            "Runs the identical admission path and writes nothing. Per type: \
             the state against what is registered, both directional verdicts, \
             every diagnostic with its schema location, which traits moved, \
             how many rows the type has, the object levels a later edit will \
             not be able to extend in place, and whether the change would be \
             admitted. Re-validation of stored rows is on unless \
             `options.revalidate` turns it off, because a dry run that skipped \
             the row check would answer a different question from the one the \
             update will ask.\n\n\
             **What it requires and what it costs.** A dry run is a read and \
             asks for read: read on the type, and -- with re-validation on, \
             the default, or with `migrations` supplied -- read on the type's \
             rows as well, which it scans in full. It needs none of the \
             ontology administration the update it previews requires, so a \
             producer can learn whether a change would be admitted before \
             asking for it. For the schema verdict alone, without reading any \
             row, pass `options.revalidate: false`",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphRegisterTypesRequest>(openapi, "Candidate definitions")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::type_compatibility)
        .json_response_with_schema::<dto::GraphTypeCompatibilityDto>(
            openapi,
            http::StatusCode::OK,
            "What each candidate would do",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::get(format!("{BASE}/types"))
        .operation_id("graph_storage.list_types")
        .summary("List registered types")
        .description(
            "Lists types, optionally narrowed by kind and by a GTS identifier \
             pattern. Keep paging while `next_cursor` is non-null, even when \
             `items` is empty: a `pattern` is applied after rows are read and \
             the scan bounds each pass, so a page can legitimately carry no \
             items and a cursor to resume from. An empty page means `nothing \
             here yet`, not `nothing left` -- only a null `next_cursor` means \
             that, and a client that stops on the empty page drops every \
             later match.",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .query_param("kind", false, "node / edge / attribute")
        .query_param("pattern", false, "GTS identifier pattern")
        .query_param_typed("limit", false, "Maximum rows", "integer")
        .query_param(
            "cursor",
            false,
            "Continuation token from a previous page's `next_cursor`",
        )
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::list_types)
        .json_response_with_schema::<dto::GraphTypeListDto>(
            openapi,
            http::StatusCode::OK,
            "Registered types",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::get(format!("{BASE}/source-namespaces"))
        .operation_id("graph_storage.list_source_namespaces")
        .summary("Source namespaces and the producer principal bound to each")
        .description(
            "A reference node's identity names a source, and a payload proves \
             nothing about who may speak for it. This is the ownership \
             boundary itself: who may write each namespace, not what is stored \
             under it",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::list_source_namespaces)
        .json_response_with_schema::<dto::GraphSourceNamespaceListDto>(
            openapi,
            http::StatusCode::OK,
            "Claimed namespaces",
        )
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::post(format!("{BASE}/source-namespaces/{{namespace}}/owner"))
        .operation_id("graph_storage.transfer_source_namespace")
        .summary("Move a source namespace to another producer principal")
        .description(
            "The only way a namespace changes hands: writing under someone \
             else's namespace is refused rather than treated as a claim. \
             Requires ontology administration, and records who moved it and \
             from whom",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("namespace", "The `source.system` value to transfer")
        .json_request::<dto::GraphTransferNamespaceRequest>(openapi, "The new owner")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::transfer_source_namespace)
        .json_response_with_schema::<dto::GraphSourceNamespaceDto>(
            openapi,
            http::StatusCode::OK,
            "The namespace after the transfer",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    OperationBuilder::get(format!("{BASE}/types/{{gts_type_id}}"))
        .operation_id("graph_storage.get_type")
        .summary("One type with its schema and effective traits")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("gts_type_id", "Canonical GTS identifier")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::get_type)
        .json_response_with_schema::<dto::GraphTypeDto>(
            openapi,
            http::StatusCode::OK,
            "The registered type",
        )
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `POST /types:registerEach`: a batch whose refused types do not stop the
/// others.
fn register_each_route(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::post(format!("{BASE}/types:registerEach"))
        .operation_id("graph_storage.register_types_each")
        .summary("Register each type on its own")
        .description(
            "Takes what `POST /types` takes and registers the types one by one, in batch \
             order: a refused type is listed in `refused` with its reason, and the others \
             are registered. 200 whatever was refused. An error is about the whole call; \
             types registered before it stay registered, and repeating the call is safe",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphRegisterTypesRequest>(openapi, "Type definitions")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::register_types_each)
        .json_response_with_schema::<dto::GraphTypeRegistrationReportDto>(
            openapi,
            http::StatusCode::OK,
            "What was registered and what was refused",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `POST /scopes:purge`: a scope's nodes and their edges, removed for good.
fn purge_scope_route(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::post(format!("{BASE}/scopes:purge"))
        .operation_id("graph_storage.purge_scope")
        .summary("Remove a scope's nodes and their edges for good")
        .description(
            "Every node of the tenant whose payload carries `attribute = value`, live or \
             soft-deleted, and every edge incident to one, in batches of \
             offboarding_batch nodes. `complete` false means rows are left: call again. \
             Authorized as `purge`",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphPurgeScopeRequest>(openapi, "The scope")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::purge_scope)
        .json_response_with_schema::<dto::GraphPurgeScopeResultDto>(
            openapi,
            http::StatusCode::OK,
            "What was removed, and whether the scope is empty",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// Ingest and the two soft deletes.
fn write_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::post(format!("{BASE}/ingest"))
        .operation_id("graph_storage.ingest")
        .summary("Nodes and edges in one transaction")
        .description(
            "Applies one atomic batch. Upserts replace a row's mutable state \
             wholesale, so an omitted field is cleared rather than preserved, \
             and the graph revision advances only when stored state actually \
             changed. Send `Idempotency-Key` to make a retry replay rather \
             than re-execute",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphIngestRequest>(openapi, "Nodes and edges to apply")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::ingest)
        .json_response_with_schema::<dto::GraphIngestResultDto>(
            openapi,
            http::StatusCode::OK,
            "Counts and the revision the batch committed",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// The two reads that answer with edges and leave the nodes unread.
fn edge_graph_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    let router = OperationBuilder::post(format!("{BASE}/graph/traverse:edges"))
        .operation_id("graph_storage.traverse_edges")
        .summary("A traversal's edges, without its nodes")
        .description(
            "The edges of the walk `/graph/traverse` makes for the same body. \
             Endpoints are named by key and no node is read, so a hub's neighbours \
             cost their edges and not their payloads, and `response_max_bytes` \
             holds edges alone",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphTraverseRequest>(openapi, "Seeds and bounds")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::traverse_edges)
        .json_response_with_schema::<dto::GraphEdgeTraversalResponseDto>(
            openapi,
            http::StatusCode::OK,
            "The traversed edges",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    OperationBuilder::post(format!("{BASE}/graph/edges:among"))
        .operation_id("graph_storage.list_edges_among")
        .summary("The edges between the nodes of a set")
        .description(
            "A page of the edges whose both endpoints are among node_keys (at most \
             node_batch_max). A page that reaches the response byte budget is \
             shorter than `limit`; continue until `next_cursor` is null",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphEdgesAmongRequest>(openapi, "The nodes and the edge filters")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::list_edges_among)
        .json_response_with_schema::<dto::GraphEdgesAmongDto>(
            openapi,
            http::StatusCode::OK,
            "One page of the edges",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `POST /nodes:batchGet`: the nodes named by a list of keys.
fn batch_get_route(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::post(format!("{BASE}/nodes:batchGet"))
        .operation_id("graph_storage.get_nodes")
        .summary("Nodes by key, in one call")
        .description(
            "At most node_batch_max keys. The nodes come back in the order asked, \
             with payload and envelope and without adjacency; keys no visible live \
             node holds are listed in `missing`, keys the response budget left \
             unread in `unread`",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphNodeBatchRequest>(openapi, "The keys to read")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::get_nodes)
        .json_response_with_schema::<dto::GraphNodeBatchDto>(
            openapi,
            http::StatusCode::OK,
            "The nodes found, the keys missing and the keys unread",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi)
}

/// A node's edges, a page at a time.
fn edge_list_route(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::get(format!("{BASE}/nodes/{{node_key}}/edges"))
        .operation_id("graph_storage.list_node_edges")
        .summary("A node's edges, a page at a time")
        .description(
            "Every live edge incident to the node, with payload and audit \
             envelope, in storage order: the full edge set of a hub whose node \
             read stops at `node_read_max_adjacency`. An edge is listed only \
             when both its endpoints are visible to the caller. Keep paging \
             while `next_cursor` is non-null, even when `items` is short or \
             empty: a skipped edge still moves the position. The cursor is \
             bound to the node, `direction`, `edge_type_pattern` and \
             `discriminator`, and refused under others.",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("node_key", "Producer-supplied node key")
        .query_param(
            "direction",
            false,
            "`outgoing`, `incoming` or `either` (the default)",
        )
        .query_param_array(
            "edge_type_pattern",
            false,
            "GTS pattern the edge type must match; repeat for several",
            "string",
        )
        .query_param_array(
            "discriminator",
            false,
            "Discriminator the edge must carry; repeat for several",
            "string",
        )
        .query_param_typed(
            "limit",
            false,
            "Page size, at most edge_list_max_page (also the default)",
            "integer",
        )
        .query_param(
            "cursor",
            false,
            "Continuation token from a previous page's `next_cursor`",
        )
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::list_node_edges)
        .json_response_with_schema::<dto::GraphEdgeListDto>(
            openapi,
            http::StatusCode::OK,
            "One page of the node's edges",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// Node read, tabular projection and the revision surface.
fn read_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    let router = OperationBuilder::get(format!("{BASE}/nodes/{{node_key}}"))
        .operation_id("graph_storage.get_node")
        .summary("Node with payload and bounded adjacency")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("node_key", "Producer-supplied node key")
        .query_param_typed(
            "adjacency_limit",
            false,
            "Maximum incident edges per direction",
            "integer",
        )
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::get_node)
        .json_response_with_schema::<dto::GraphNodeDto>(openapi, http::StatusCode::OK, "The node")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::get(format!("{BASE}/edges/{{edge_key}}"))
        .operation_id("graph_storage.get_edge")
        .summary("Edge with payload and audit envelope")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("edge_key", "Gear-derived edge key")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::get_edge)
        .json_response_with_schema::<dto::GraphEdgeDto>(openapi, http::StatusCode::OK, "The edge")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = edge_list_route(router, openapi);

    let router = batch_get_route(router, openapi);

    let router = OperationBuilder::get(format!("{BASE}/nodes:count"))
        .operation_id("graph_storage.count_nodes")
        .summary("Count a listing")
        .description(
            "How many nodes `GET /nodes` lists for the same `type_pattern` and \
             `$filter`, across all its pages. Exact up to the deployment's \
             `projection_count_max`; past it the answer is that ceiling with \
             `capped: true`. A count has no pages, so `$orderby`, `$top`, \
             `cursor` and `$select` are refused. A custom-method suffix rather \
             than a `/count` segment, so every node key, `count` included, \
             keeps its own path",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .query_param(
            "type_pattern",
            false,
            "Comma-separated GTS identifier patterns narrowing the count",
        )
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::count_nodes)
        .json_response_with_schema::<dto::GraphNodeCountDto>(
            openapi,
            http::StatusCode::OK,
            "The count",
        )
        .with_odata_filter::<graph_storage_sdk::models::NodeFilterField>()
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::get(format!("{BASE}/nodes"))
        .operation_id("graph_storage.project_nodes")
        .summary("Tabular projection")
        .description(
            "Binds the five accepted OData system query options; any other \
             option is rejected rather than ignored. `$filter` and `$orderby` \
             accept the four column fields and, when `type_pattern` selects \
             types, any payload path every selected type declares in its \
             `index` trait, spelled as an OData path (`payload/severity`, \
             `payload/loc/line`); an undeclared path is refused naming the \
             declared alternatives",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .query_param_typed("limit", false, "Page size hint", "integer")
        .query_param("cursor", false, "Opaque CursorV1 continuation token")
        .query_param(
            "type_pattern",
            false,
            "Comma-separated GTS identifier patterns narrowing the projection",
        )
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::project_nodes)
        .json_response_with_schema::<toolkit_odata::Page<dto::GraphNodeRowDto>>(
            openapi,
            http::StatusCode::OK,
            "One page of nodes",
        )
        .with_odata_filter::<graph_storage_sdk::models::NodeFilterField>()
        .with_odata_orderby::<graph_storage_sdk::models::NodeFilterField>()
        .with_odata_select()
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::delete(format!("{BASE}/nodes/{{node_key}}"))
        .operation_id("graph_storage.delete_node")
        .summary("Soft-delete a node and its incident edges, or purge them")
        .description(
            "`mode=soft` (the default) tombstones the node and its incident edges. \
             `mode=purge` removes the node, live or tombstoned, and every edge \
             incident to it for good, freeing the key; it needs the `purge` \
             permission and answers 204 whether or not a node was stored under \
             the key. A retry after an unknown outcome finds whatever node holds \
             the key by then; where keys are reused, purge with \
             `expected_created_at` (the node's envelope `created_at`), which \
             answers 409 for any other node under the key",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("node_key", "Producer-supplied node key")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .query_param("mode", false, "`soft` (default) or `purge`")
        .query_param_typed(
            "only_tombstoned",
            false,
            "With `mode=purge`: purge only a node already soft-deleted; 409 for a live one",
            "boolean",
        )
        .query_param(
            "expected_created_at",
            false,
            "With `mode=purge`: purge only the node whose envelope `created_at` is this RFC 3339 instant; 409 for another node under the key",
        )
        .handler(handlers::delete_node)
        .json_response_with_schema::<dto::GraphDeleteResultDto>(
            openapi,
            http::StatusCode::OK,
            "What was tombstoned",
        )
        .no_content_response(http::StatusCode::NO_CONTENT, "Purged, or nothing to purge")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    OperationBuilder::delete(format!("{BASE}/edges/{{edge_key}}"))
        .operation_id("graph_storage.delete_edge")
        .summary("Soft-delete one edge")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("edge_key", "Derived edge key")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .query_param_typed(
            "expected_version",
            false,
            "Delete the edge only at this version, and answer 409 `VERSION_MISMATCH` if it \
             was written since",
            "integer",
        )
        .handler(handlers::delete_edge)
        .json_response_with_schema::<dto::GraphDeleteResultDto>(
            openapi,
            http::StatusCode::OK,
            "What was tombstoned",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// Search and traversal — the retrieval surface.
fn query_routes(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    let router = OperationBuilder::post(format!("{BASE}/search"))
        .operation_id("graph_storage.search")
        .summary("Lexical, vector or hybrid search")
        .description(
            "Hybrid runs both arms independently and fuses them with \
             Reciprocal Rank Fusion; every hit reports which arms matched and \
             at what rank in each",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphSearchRequest>(openapi, "The search request")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::search)
        .json_response_with_schema::<dto::GraphSearchResponseDto>(
            openapi,
            http::StatusCode::OK,
            "Fused hits",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::post(format!("{BASE}/graph/traverse"))
        .operation_id("graph_storage.traverse")
        .summary("Seeded, depth-bounded traversal")
        .description(
            "Breadth-first expansion from authorized seeds. Seeds always \
             survive truncation, and a stopped walk always says why",
        )
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphTraverseRequest>(openapi, "Seeds and bounds")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::traverse)
        .json_response_with_schema::<dto::GraphTraversalResponseDto>(
            openapi,
            http::StatusCode::OK,
            "The reached subgraph",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = edge_graph_routes(router, openapi);

    let router = OperationBuilder::post(format!("{BASE}/graph/neighborhood"))
        .operation_id("graph_storage.neighborhood")
        .summary("Bounded neighborhood projection")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .json_request::<dto::GraphNeighborhoodRequest>(openapi, "Root and bounds")
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::neighborhood)
        .json_response_with_schema::<dto::GraphTraversalResponseDto>(
            openapi,
            http::StatusCode::OK,
            "The neighborhood",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    let router = OperationBuilder::get(format!("{BASE}/health/ready"))
        .operation_id("graph_storage.readiness")
        .summary("Readiness per capability, with named problems")
        .description(
            "Per-component state: `healthy`, `degraded`, `unhealthy`, or \
             `not_implemented` for a capability this build does not ship, \
             each with what it blocks and the condition being waited on. The \
             aggregate is ready unless a component whose failure blocks \
             everything is unhealthy; an embedding-space mismatch is unhealthy \
             and leaves the gear ready, blocking only the vector arms. \
             Answers 200 whatever the state: readiness is a state to read",
        )
        .tag(API_TAG)
        .anonymous()
        .exposed()
        .handler(handlers::readiness)
        .json_response_with_schema::<dto::GraphReadinessDto>(
            openapi,
            http::StatusCode::OK,
            "Per-capability readiness",
        )
        // No error responses: this route answers 200 whatever the state, and
        // advertising 500 or 503 would have a generated client handle
        // failures it can never receive — the opposite of what the readiness
        // matrix promises, which is that the health endpoints answer
        // precisely when other things are down.
        .register(router, openapi);

    OperationBuilder::get(format!("{BASE}/revision"))
        .operation_id("graph_storage.revision")
        .summary("The caller-visible graph revision")
        .description("The `(source_epoch, graph_revision)` identity every read reports")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .query_param_typed("tenant", false, TENANT_PARAM, "string")
        .handler(handlers::revision)
        .json_response_with_schema::<dto::GraphRevisionDto>(
            openapi,
            http::StatusCode::OK,
            "The current revision",
        )
        .error_401(openapi)
        .error_404(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use toolkit::api::OperationSpec;

    /// Registers nothing, but the builder's own schema checks still run — and
    /// those are what this test is for.
    struct NoopRegistry;

    impl OpenApiRegistry for NoopRegistry {
        fn register_operation(&self, _spec: &OperationSpec) {}

        fn ensure_schema_raw(
            &self,
            name: &str,
            _schemas: Vec<(
                String,
                utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
            )>,
        ) -> String {
            name.to_owned()
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Every route registers its `OpenAPI` schemas without panicking.
    ///
    /// The platform refuses a component named `Vec` — every `Vec<T>` resolves
    /// to it, so two list responses would clobber each other — and it refuses
    /// it by assertion, at registration time. Without this test that assertion
    /// fires during boot, which is a long way from the line that caused it.
    ///
    /// The service-carrying `register_routes` is deliberately not exercised:
    /// it only adds the `Extension` layer, and constructing a `PolicyEnforcer`
    /// would drag a PDP into a test about schemas.
    #[test]
    fn every_route_registers_its_schemas() {
        let registry = NoopRegistry;
        let router = Router::new();
        let router = ontology_routes(router, &registry);
        let router = write_routes(router, &registry);
        let router = register_each_route(router, &registry);
        let router = purge_scope_route(router, &registry);
        let router = read_routes(router, &registry);
        drop(query_routes(router, &registry));
    }

    /// Keeps the operations it is shown, so a test can read the spec.
    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<OperationSpec>>);

    impl OpenApiRegistry for Recorder {
        fn register_operation(&self, spec: &OperationSpec) {
            self.0.lock().expect("not poisoned").push(spec.clone());
        }

        fn ensure_schema_raw(
            &self,
            name: &str,
            _schemas: Vec<(
                String,
                utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
            )>,
        ) -> String {
            name.to_owned()
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// The edge listing's repeatable filters are declared as arrays, the
    /// `?key=a&key=b` encoding its handler decodes; declared as plain strings,
    /// a client generated from the spec could send only one value.
    #[test]
    fn the_edge_listing_declares_its_repeatable_filters_as_arrays() {
        let recorder = Recorder::default();
        drop(edge_list_route(Router::new(), &recorder));
        let specs = recorder.0.lock().expect("not poisoned");
        let spec = specs.first().expect("the route registers");
        for name in ["edge_type_pattern", "discriminator"] {
            let param = spec
                .params
                .iter()
                .find(|param| param.name == name)
                .unwrap_or_else(|| panic!("`{name}` is declared"));
            assert!(param.array, "`{name}` repeats");
        }
    }
}

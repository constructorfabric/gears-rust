//! REST handlers. Thin by construction: they translate DTOs, read the
//! idempotency header, and delegate. Every admission bound and every
//! authorization decision lives in the domain services, so the `ClientHub` path
//! cannot be a weaker door into the same data.

use std::sync::Arc;

use axum::extract::{Path, Query, RawQuery};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use graph_storage_sdk::models as m;
use serde::Deserialize;
use toolkit::api::odata::OData;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use crate::api::rest::dto;
use crate::domain::error::DomainError;
use crate::domain::service::GraphServices;

pub type ApiResult<T> = Result<T, CanonicalError>;

/// Idempotency travels in the platform header; the body field is the SDK's
/// mirror of it, and the header wins when both are present.
fn idempotency_key(headers: &HeaderMap, body: Option<String>) -> Option<String> {
    headers
        .get(toolkit_http::IDEMPOTENCY_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or(body)
}

/// One migration step, or a named refusal.
///
/// The fields a step does not use must be *absent*, not ignored: a `drop`
/// carrying a `value` means the caller believes something will happen to it.
fn migration_step(step: &dto::GraphMigrationStepDto) -> Result<m::MigrationStep, DomainError> {
    let unexpected = |names: &[(&str, bool)]| -> Result<(), DomainError> {
        for (name, present) in names {
            if *present {
                return Err(DomainError::invalid(format!(
                    "a `{}` step takes no `{name}`",
                    step.op
                )));
            }
        }
        Ok(())
    };
    let required = |name: &str, value: Option<String>| {
        value.ok_or_else(|| DomainError::invalid(format!("a `{}` step needs `{name}`", step.op)))
    };
    match step.op.as_str() {
        "rename" => {
            unexpected(&[
                ("path", step.path.is_some()),
                ("value", step.value.is_some()),
            ])?;
            Ok(m::MigrationStep::Rename {
                from: required("from", step.from.clone())?,
                to: required("to", step.to.clone())?,
            })
        }
        "default" => {
            unexpected(&[("from", step.from.is_some()), ("to", step.to.is_some())])?;
            let path = required("path", step.path.clone())?;
            let value = step
                .value
                .clone()
                .ok_or_else(|| DomainError::invalid("a `default` step needs `value`".to_owned()))?;
            Ok(m::MigrationStep::Default { path, value })
        }
        "drop" => {
            unexpected(&[
                ("from", step.from.is_some()),
                ("to", step.to.is_some()),
                ("value", step.value.is_some()),
            ])?;
            Ok(m::MigrationStep::Drop {
                path: required("path", step.path.clone())?,
            })
        }
        other => Err(DomainError::invalid(format!(
            "`{other}` is not a migration step; the set is `rename`, `default`, `drop`"
        ))),
    }
}

fn migrations(
    declared: Option<Vec<dto::GraphTypeMigrationDto>>,
) -> Result<Vec<m::MigrationSpec>, DomainError> {
    let mut out: Vec<m::MigrationSpec> = Vec::new();
    for migration in declared.unwrap_or_default() {
        if out.iter().any(|m| m.type_id == migration.type_id) {
            return Err(DomainError::invalid(format!(
                "`{}` carries more than one migration; declare one plan per type",
                migration.type_id
            )));
        }
        let mut steps = Vec::with_capacity(migration.steps.len());
        for step in &migration.steps {
            steps.push(migration_step(step)?);
        }
        out.push(m::MigrationSpec {
            type_id: migration.type_id,
            steps,
        });
    }
    Ok(out)
}

/// `options.on_existing` / `options.revalidate`, refusing an unknown mode
/// rather than defaulting it: a caller who misspells `update` must not be
/// silently served the rejecting behaviour they were trying to leave.
fn registration_options(
    options: Option<dto::GraphTypeRegisterOptionsDto>,
) -> Result<m::TypeRegistrationOptions, DomainError> {
    let Some(options) = options else {
        return Ok(m::TypeRegistrationOptions::default());
    };
    let on_existing = match options.on_existing.as_deref() {
        None | Some("reject") => m::OnExisting::Reject,
        Some("update") => m::OnExisting::Update,
        Some(other) => {
            return Err(DomainError::invalid(format!(
                "`{other}` is not an accepted value for `options.on_existing`; it takes `reject` or \
                 `update`"
            )));
        }
    };
    Ok(m::TypeRegistrationOptions {
        on_existing,
        revalidate: options.revalidate.unwrap_or(false),
        dry_run: false,
        migrations: Vec::new(),
    })
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn register_types(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphRegisterTypesRequest>,
) -> ApiResult<Json<Vec<dto::GraphRegisteredTypeDto>>> {
    let mut options = registration_options(request.options)?;
    options.migrations = migrations(request.migrations)?;
    let batch: Vec<m::TypeRegistration> = request.types.into_iter().map(Into::into).collect();
    let registered = services
        .register_types_with(target.call(&ctx), batch, options)
        .await?;
    Ok(Json(registered.into_iter().map(Into::into).collect()))
}

/// Register each type on its own, reporting the refused ones.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn register_types_each(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphRegisterTypesRequest>,
) -> ApiResult<Json<dto::GraphTypeRegistrationReportDto>> {
    let mut options = registration_options(request.options)?;
    options.migrations = migrations(request.migrations)?;
    let batch: Vec<m::TypeRegistration> = request.types.into_iter().map(Into::into).collect();
    let report = services
        .register_types_each(target.call(&ctx), batch, options)
        .await?;
    Ok(Json(report.into()))
}

/// The dry run: every verdict, no write.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn type_compatibility(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphRegisterTypesRequest>,
) -> ApiResult<Json<dto::GraphTypeCompatibilityDto>> {
    // Re-validation defaults *on* here and off on the write path: the whole
    // point of asking is to be told whether the change would go through, and
    // a dry run that skipped the row check would answer a different question
    // from the one the update will ask.
    let revalidate = request
        .options
        .as_ref()
        .and_then(|options| options.revalidate)
        .unwrap_or(true);
    // A dry run takes migrations as well, and that is the point: "what would
    // this plan do to my rows" is the question worth asking before it runs.
    let plans = migrations(request.migrations)?;
    let batch: Vec<m::TypeRegistration> = request.types.into_iter().map(Into::into).collect();
    let items = services
        .type_compatibility(target.call(&ctx), batch, revalidate, plans)
        .await?;
    Ok(Json(dto::GraphTypeCompatibilityDto {
        items: items.into_iter().map(Into::into).collect(),
    }))
}

/// Readiness. No `SecurityContext`: the matrix keeps this endpoint answering
/// when the authorization resolver is the thing that is down, and it reports
/// capabilities rather than content.
///
/// Always `200`. Readiness is a state to read, not a request that failed —
/// the body says what is wrong, and a caller that wants a status code reads
/// `ready`.
#[tracing::instrument(skip_all)]
pub async fn readiness(
    Extension(services): Extension<Arc<GraphServices>>,
) -> ApiResult<Json<dto::GraphReadinessDto>> {
    Ok(Json(services.readiness().await.into()))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn list_source_namespaces(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
) -> ApiResult<Json<dto::GraphSourceNamespaceListDto>> {
    let items = services.list_source_namespaces(target.call(&ctx)).await?;
    Ok(Json(dto::GraphSourceNamespaceListDto {
        items: items.into_iter().map(Into::into).collect(),
    }))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn transfer_source_namespace(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Path(namespace): Path<String>,
    Json(request): Json<dto::GraphTransferNamespaceRequest>,
) -> ApiResult<Json<dto::GraphSourceNamespaceDto>> {
    let row = services
        .transfer_source_namespace(target.call(&ctx), &namespace, &request.owner_principal)
        .await?;
    Ok(Json(row.into()))
}

/// The tenant is the path's, never `?tenant=`: the route is about one named
/// tenant, and the policy is asked about that one.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), tenant = %tenant))]
pub async fn offboard_tenant(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Path(tenant): Path<uuid::Uuid>,
    Json(request): Json<dto::GraphOffboardRequest>,
) -> ApiResult<(http::StatusCode, Json<dto::GraphTenantOffboardingDto>)> {
    let request = request
        .try_into()
        .map_err(|message: &str| crate::domain::error::DomainError::invalid(message))?;
    let record = services.offboard_tenant(&ctx, tenant, request).await?;
    Ok((http::StatusCode::ACCEPTED, Json(record.into())))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), tenant = %tenant))]
pub async fn tenant_offboarding(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Path(tenant): Path<uuid::Uuid>,
) -> ApiResult<Json<dto::GraphTenantOffboardingDto>> {
    let record = services.tenant_offboarding(&ctx, tenant).await?;
    Ok(Json(record.into()))
}

#[derive(Debug, Deserialize)]
pub struct ListTypesParams {
    /// `node`, `edge` or `attribute`.
    pub kind: Option<String>,
    /// GTS identifier pattern, resolved by the platform matcher. Spelled
    /// `pattern`, not `$filter`: it is not an `OData` filter over columns, and
    /// binding it as one would promise a filter surface the ontology has not
    /// got.
    pub pattern: Option<String>,
    pub limit: Option<u32>,
    /// The `next_cursor` of a previous page, to continue it.
    pub cursor: Option<String>,
    /// The target tenant (`?tenant=`, gears-rust #5623). Named here rather
    /// than read by a second extractor: the catch-all below sees the whole
    /// query string, so a parameter this struct does not name is refused.
    pub tenant: Option<uuid::Uuid>,
    /// Anything else the caller sent. Collected so it can be refused: a
    /// parameter silently ignored is a filter the caller believes is applied,
    /// which is the failure mode the projection's `OData` binding exists to
    /// prevent — the catalog owes callers the same.
    #[serde(flatten)]
    pub rest: std::collections::BTreeMap<String, String>,
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?params.tenant))]
pub async fn list_types(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(params): Query<ListTypesParams>,
) -> ApiResult<Json<dto::GraphTypeListDto>> {
    if let Some(unknown) = params.rest.keys().next() {
        return Err(DomainError::invalid(format!(
            "`{unknown}` is not an accepted query option; the type catalog takes \
             `kind`, `pattern`, `limit`, `cursor` and `tenant`"
        ))
        .into());
    }
    let target = dto::TargetTenantParam {
        tenant: params.tenant,
    };
    // Through the SDK, like every other closed enum on this surface: a match
    // written out here is one a maintainer can give a default arm, and the
    // spelling would be free to drift from the encoder that produced it.
    let kind = params
        .kind
        .as_deref()
        .map(str::parse::<m::TypeKind>)
        .transpose()
        .map_err(|unknown| {
            DomainError::invalid(format!("{unknown}; expected node, edge or attribute"))
        })?;
    let page = services
        .list_types(
            target.call(&ctx),
            m::TypeQuery {
                kind,
                pattern: params.pattern,
                top: params.limit,
                cursor: params.cursor,
            },
        )
        .await?;
    Ok(Json(dto::GraphTypeListDto {
        items: page.items.into_iter().map(Into::into).collect(),
        next_cursor: page.next_cursor,
        revision: page.revision.into(),
    }))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn get_type(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Path(type_id): Path<String>,
) -> ApiResult<Json<dto::GraphTypeDto>> {
    let record = services.get_type(target.call(&ctx), &type_id).await?;
    Ok(Json(record.into()))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn ingest(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    headers: HeaderMap,
    Json(request): Json<dto::GraphIngestRequest>,
) -> ApiResult<Json<dto::GraphIngestResultDto>> {
    let key = idempotency_key(&headers, request.idempotency_key);
    let ingest = m::IngestRequest {
        nodes: request.nodes.into_iter().map(Into::into).collect(),
        edges: request.edges.into_iter().map(Into::into).collect(),
        options: m::IngestOptions {
            create_phantoms: request.options.create_phantoms,
            report_per_item: request.options.report_per_item,
            embed: request.options.embed,
        },
        replace_scope: request.replace_scope.map(Into::into),
        idempotency_key: key,
    };
    let outcome = services.ingest(target.call(&ctx), ingest).await?;
    Ok(Json(outcome.into()))
}

#[derive(Debug, Deserialize)]
pub struct GetNodeParams {
    pub adjacency_limit: Option<u32>,
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn get_node(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Path(node_key): Path<String>,
    Query(params): Query<GetNodeParams>,
) -> ApiResult<Json<dto::GraphNodeDto>> {
    let view = services
        .get_node(target.call(&ctx), &node_key, params.adjacency_limit)
        .await?;
    Ok(Json(view.into()))
}

/// The nodes named by a list of keys, in one call.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn get_nodes(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphNodeBatchRequest>,
) -> ApiResult<Json<dto::GraphNodeBatchDto>> {
    let batch = services
        .get_nodes(target.call(&ctx), &request.node_keys)
        .await?;
    Ok(Json(batch.into()))
}

/// One edge as an element.
///
/// The envelope on the answer is the point of the surface: `fr-audit-envelope`
/// asks for it on every returned node *and* edge, and until this existed no
/// read path returned an edge as anything but a topology reference.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn get_edge(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Path(edge_key): Path<String>,
) -> ApiResult<Json<dto::GraphEdgeDto>> {
    let view = services.get_edge(target.call(&ctx), &edge_key).await?;
    Ok(Json(view.into()))
}

/// The query of `GET /nodes/{node_key}/edges`. Decoded with
/// `serde_html_form` rather than the axum extractor, because
/// `edge_type_pattern` and `discriminator` repeat and `serde_urlencoded`
/// cannot collect a repeated key; unknown keys are refused rather than
/// ignored, as on the type catalog.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListNodeEdgesParams {
    pub direction: Option<String>,
    #[serde(default)]
    pub edge_type_pattern: Vec<String>,
    #[serde(default)]
    pub discriminator: Vec<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
    pub tenant: Option<uuid::Uuid>,
}

/// One page of a node's edges, payloads and envelopes included: the full
/// edge set of a hub whose node read stops at `node_read_max_adjacency`.
#[tracing::instrument(
    skip_all,
    fields(user.id = %ctx.subject_id(), target_tenant = tracing::field::Empty)
)]
pub async fn list_node_edges(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Path(node_key): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<dto::GraphEdgeListDto>> {
    let params: ListNodeEdgesParams =
        serde_html_form::from_str(query.as_deref().unwrap_or_default()).map_err(|error| {
            DomainError::invalid(format!(
                "{error}; the edge listing takes `direction`, `edge_type_pattern`, \
                 `discriminator`, `limit`, `cursor` and `tenant`"
            ))
        })?;
    tracing::Span::current().record("target_tenant", tracing::field::debug(&params.tenant));
    let target = dto::TargetTenantParam {
        tenant: params.tenant,
    };
    let page = services
        .list_node_edges(
            target.call(&ctx),
            m::NodeEdgesRequest {
                node_key,
                direction: parse_direction(params.direction.as_deref())?,
                edge_type_patterns: params.edge_type_pattern,
                discriminators: params.discriminator,
                limit: params.limit,
                cursor: params.cursor,
            },
        )
        .await?;
    Ok(Json(dto::GraphEdgeListDto {
        items: page.items.into_iter().map(Into::into).collect(),
        next_cursor: page.next_cursor,
        revision: page.revision.into(),
    }))
}

/// Tabular projection.
///
/// The `OData` extractor is the platform binding: it parses and validates the
/// five accepted system query options — `cursor` included, as the documented
/// alias for `$skiptoken` — and refuses anything else, so an option a client
/// believes is applied can never be quietly dropped.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn project_nodes(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Query(params): Query<ProjectionTypeParams>,
    OData(query): OData,
) -> ApiResult<axum::response::Response> {
    let patterns = params.patterns();
    let selected = query.select.clone();
    let page = services
        .project_nodes(target.call(&ctx), &patterns, query)
        .await?;
    Ok(toolkit::api::select::selected_page_response(
        page.map_items(dto::GraphNodeRowDto::from),
        selected.as_deref(),
    ))
}

/// How many nodes the projection lists for the same `type_pattern` and
/// `$filter`. The same `OData` extractor binds the query, so a `$filter` means
/// here what it means on the listing; the options a count has no use for are
/// refused by the service.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn count_nodes(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Query(params): Query<ProjectionTypeParams>,
    OData(query): OData,
) -> ApiResult<Json<dto::GraphNodeCountDto>> {
    let patterns = params.patterns();
    let count = services
        .count_nodes(target.call(&ctx), &patterns, query)
        .await?;
    Ok(Json(count.into()))
}

/// The condition of an edge delete.
#[derive(Debug, Deserialize)]
pub struct EdgeDeleteParams {
    /// Delete the edge only at this version.
    pub expected_version: Option<i64>,
}

/// The type narrowing of a projection.
///
/// A plain parameter rather than an `OData` option: a GTS pattern is not a
/// filter expression over columns, and the interned type reference the rows
/// actually carry is not addressable in one either.
#[derive(Debug, Deserialize)]
pub struct ProjectionTypeParams {
    /// Comma-separated GTS identifier patterns.
    pub type_pattern: Option<String>,
}

impl ProjectionTypeParams {
    /// The patterns, split on commas and trimmed. The one reading of the
    /// parameter for the listing and its count, which must narrow alike.
    #[must_use]
    pub fn patterns(&self) -> Vec<String> {
        self.type_pattern
            .as_deref()
            .map(|raw| raw.split(',').map(|p| p.trim().to_owned()).collect())
            .unwrap_or_default()
    }
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn delete_node(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Query(params): Query<DeleteNodeParams>,
    Path(node_key): Path<String>,
) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse as _;
    match params.mode()? {
        DeleteMode::Soft => {
            // A purge precondition on a soft delete would be ignored, and a
            // caller that sent `expected_created_at` to make sure it removes
            // one node would be told it succeeded against whichever node
            // holds the key. Refused rather than dropped.
            if params.only_tombstoned || params.expected_created_at.is_some() {
                return Err(DomainError::invalid(
                    "`only_tombstoned` and `expected_created_at` need `mode=purge`; a soft \
                     delete takes neither",
                )
                .into());
            }
            let outcome = services.delete_node(target.call(&ctx), &node_key).await?;
            Ok(Json(dto::GraphDeleteResultDto::from(outcome)).into_response())
        }
        // `204` whether or not a node was stored under the key: a purge is
        // idempotent, so a caller retrying after an unknown outcome gets the
        // answer it got the first time (gears-rust #5194).
        DeleteMode::Purge => {
            let expected_created_at = params
                .expected_created_at
                .as_deref()
                .map(|text| {
                    time::OffsetDateTime::parse(
                        text,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .map_err(|error| {
                        DomainError::invalid(format!(
                            "expected_created_at `{text}` is not an RFC 3339 timestamp: {error}"
                        ))
                    })
                })
                .transpose()?;
            let options = graph_storage_sdk::models::PurgeOptions {
                only_tombstoned: params.only_tombstoned,
                expected_created_at,
            };
            services
                .purge_node(target.call(&ctx), &node_key, options)
                .await?;
            Ok(axum::http::StatusCode::NO_CONTENT.into_response())
        }
    }
}

/// Remove a scope's nodes and their edges for good, in batches.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn purge_scope(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphPurgeScopeRequest>,
) -> ApiResult<Json<dto::GraphPurgeScopeResultDto>> {
    let outcome = services
        .purge_scope(
            target.call(&ctx),
            graph_storage_sdk::models::PurgeScopeRequest {
                attribute: request.attribute,
                value: request.value,
            },
        )
        .await?;
    Ok(Json(outcome.into()))
}

/// What `DELETE /nodes/{node_key}` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteMode {
    /// Tombstone the node and its incident edges (the default).
    Soft,
    /// Remove the node and every incident edge for good.
    Purge,
}

impl DeleteNodeParams {
    /// The mode named, parsed here rather than by serde so an unknown one is
    /// refused with the problem document every other refusal of this surface
    /// uses, not the extractor's plain-text rejection.
    fn mode(&self) -> Result<DeleteMode, DomainError> {
        match self.mode.as_deref() {
            None | Some("soft") => Ok(DeleteMode::Soft),
            Some("purge") => Ok(DeleteMode::Purge),
            Some(other) => Err(DomainError::invalid(format!(
                "mode `{other}`; expected soft or purge"
            ))),
        }
    }
}

/// `?mode=` on `DELETE /nodes/{node_key}`: `soft` (the default) tombstones,
/// `purge` removes for good.
#[derive(Debug, Deserialize)]
pub struct DeleteNodeParams {
    pub mode: Option<String>,
    /// With `mode=purge`: purge only a node already soft-deleted, and answer
    /// `409` for a live one -- the retry-safe form where a key can be written
    /// again (`PurgeOptions::only_tombstoned`).
    #[serde(default)]
    pub only_tombstoned: bool,
    /// With `mode=purge`: purge only the node created at this RFC 3339
    /// instant -- its envelope's `created_at` -- and answer `409` for any
    /// other (`PurgeOptions::expected_created_at`).
    pub expected_created_at: Option<String>,
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn delete_edge(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Query(condition): Query<EdgeDeleteParams>,
    Path(edge_key): Path<String>,
) -> ApiResult<Json<dto::GraphDeleteResultDto>> {
    let options = m::DeleteEdgeOptions {
        expected_version: condition.expected_version,
    };
    let outcome = services
        .delete_edge(target.call(&ctx), &edge_key, options)
        .await?;
    Ok(Json(outcome.into()))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn search(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphSearchRequest>,
) -> ApiResult<Json<dto::GraphSearchResponseDto>> {
    // The SDK owns both directions of this spelling, so a hand-rolled match
    // here cannot drift from the encoder or acquire a default arm.
    let mode: m::SearchMode = request.mode.parse().map_err(|unknown| {
        DomainError::invalid(format!("{unknown}; expected lexical, vector or hybrid"))
    })?;
    let arm_limit = request.arm_limit.unwrap_or(20);
    let response = services
        .search(
            target.call(&ctx),
            m::SearchRequest {
                mode,
                query: request.query,
                arm_limit,
                limit: request.limit.unwrap_or(arm_limit),
                type_patterns: request.type_patterns,
            },
        )
        .await?;
    Ok(Json(response.into()))
}

/// The SDK owns both directions of this spelling, as for the search mode.
fn parse_direction(raw: Option<&str>) -> Result<Option<m::Direction>, DomainError> {
    raw.map(|raw| {
        raw.parse::<m::Direction>().map_err(|unknown| {
            DomainError::invalid(format!("{unknown}; expected outgoing, incoming or either"))
        })
    })
    .transpose()
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn traverse(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphTraverseRequest>,
) -> ApiResult<Json<dto::GraphTraversalResponseDto>> {
    let response = services
        .traverse(target.call(&ctx), traverse_request(request)?)
        .await?;
    Ok(Json(response.into()))
}

/// The traversal's edges, its nodes left unread.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn traverse_edges(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphTraverseRequest>,
) -> ApiResult<Json<dto::GraphEdgeTraversalResponseDto>> {
    let response = services
        .traverse_edges(target.call(&ctx), traverse_request(request)?)
        .await?;
    Ok(Json(response.into()))
}

fn traverse_request(request: dto::GraphTraverseRequest) -> ApiResult<m::TraverseRequest> {
    Ok(m::TraverseRequest {
        seeds: request.seeds,
        depth: request.depth,
        edge_type_patterns: request.edge_type_patterns,
        node_type_patterns: request.node_type_patterns,
        max_nodes: request.max_nodes,
        direction: parse_direction(request.direction.as_deref())?,
        edge_discriminators: request.edge_discriminators,
        include_edge_payload: request.include_edge_payload,
    })
}

/// The edges between the nodes of a set, a page at a time.
#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn list_edges_among(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphEdgesAmongRequest>,
) -> ApiResult<Json<dto::GraphEdgesAmongDto>> {
    let page = services
        .list_edges_among(
            target.call(&ctx),
            m::EdgesAmongRequest {
                node_keys: request.node_keys,
                edge_type_patterns: request.edge_type_patterns,
                discriminators: request.discriminators,
                include_edge_payload: request.include_edge_payload,
                limit: request.limit,
                cursor: request.cursor,
            },
        )
        .await?;
    Ok(Json(page.into()))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn neighborhood(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
    Json(request): Json<dto::GraphNeighborhoodRequest>,
) -> ApiResult<Json<dto::GraphTraversalResponseDto>> {
    let response = services
        .neighborhood(
            target.call(&ctx),
            m::NeighborhoodRequest {
                root: request.root,
                depth: request.depth,
                node_budget: request.node_budget,
                include_phantoms: request.include_phantoms,
                direction: parse_direction(request.direction.as_deref())?,
                include_edge_payload: request.include_edge_payload,
            },
        )
        .await?;
    Ok(Json(response.into()))
}

#[tracing::instrument(skip_all, fields(user.id = %ctx.subject_id(), target_tenant = ?target.tenant))]
pub async fn revision(
    Extension(ctx): Extension<SecurityContext>,
    Extension(services): Extension<Arc<GraphServices>>,
    Query(target): Query<dto::TargetTenantParam>,
) -> ApiResult<Json<dto::GraphRevisionDto>> {
    let revision = services.revision(target.call(&ctx)).await?;
    Ok(Json(revision.into()))
}

#[cfg(test)]
mod projection_type_params_tests {
    use super::ProjectionTypeParams;

    #[test]
    fn patterns_are_split_on_commas_and_trimmed() {
        // The split does not read the patterns, so plain words stand in for
        // GTS identifiers, which the architecture lints keep out of literals.
        let params = ProjectionTypeParams {
            type_pattern: Some("first , second".to_owned()),
        };
        assert_eq!(params.patterns(), ["first", "second"]);
        assert!(
            ProjectionTypeParams { type_pattern: None }
                .patterns()
                .is_empty()
        );
    }
}

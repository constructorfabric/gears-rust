//! Read paths of the built-in store.
//!
//! Every statement is scoped by the secure ORM, and every read-path predicate
//! carries `deleted_at IS NULL` — matching the partial indexes exactly, so a
//! tombstone filter never costs a sequential scan.

use std::collections::BTreeMap;

use graph_storage_sdk::models::NodeFilterField as Field;
use graph_storage_sdk::models::{
    AdjacencyEntry, AdjacencySide, Direction, EdgeKey, EdgeRef, EdgeView, ElementEnvelope,
    GraphRevision, NodeId, NodeKey, NodeRow, NodeView, ProjectionRequest, ReadSnapshot, Subject,
};
use graph_storage_sdk::plugin_api::{
    EdgesAmongPage, EdgesAmongQuery, EmbeddingState, GraphStoreError, NodeEdgesPage,
    NodeEdgesQuery, NodeRef, StoreCtx,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, Condition, EntityTrait, ExprTrait, QuerySelect};
use toolkit_db::odata::{LimitCfg, paginate_odata};
use toolkit_db::secure::{DBRunner, SecureEntityExt};
use toolkit_odata::{Page as OdataPage, SortDir};
use uuid::Uuid;

use crate::infra::projections::{
    EdgeHop, EdgeId, EdgePayload, ListedEdge, ListedEdgePayload, NodeIdent, NodeTyped, NodeViewRow,
    TypeName, TypeTraits, edge_hop_columns, edge_id_columns, edge_payload_columns,
    listed_edge_columns, listed_edge_payload_columns, node_ident_columns, node_typed_columns,
    node_view_columns, type_name_columns, type_traits_columns,
};
use crate::infra::storage::entity::{edge, graph_meta, gts_type, node};
use crate::infra::storage::members::Members as _;
use crate::infra::storage::odata_mapper::NodeODataMapper;
use crate::infra::store::{PgGraphStore, map_db_error, map_scope_err};

/// Classify a failure of the `OData` binding.
///
/// A malformed query is not a breached bound: answering "reduce the value" to
/// a caller who named a field that does not exist sends them the wrong way,
/// and the two carry different canonical categories. Only the page-size
/// variant is genuinely `out_of_range`.
///
/// Nor is a failed server a malformed query (gears-rust #5789): the pager
/// runs the listing's statements, so a database that did not answer comes
/// back through this binding as `Db`, and answering it as `InvalidQuery` told
/// the caller to fix a request that was fine and not to retry it. It is
/// `Unavailable`, worded and logged as every other database failure of the
/// store (`map_db_error`), so the driver's text stays in the log. It is not
/// yet classified by SQLSTATE as the store's other database errors are
/// (`map_db_err`): the pager reports it as text, without the code
/// (gears-rust #5914). The match names every variant, so a new one is
/// classified where it is added rather than defaulting to the caller's fault.
fn map_odata_err(error: &toolkit_odata::Error) -> GraphStoreError {
    use toolkit_odata::Error as E;
    match error {
        E::InvalidLimit => GraphStoreError::LimitExceeded {
            what: error.to_string(),
        },
        // The caller named something the projection does not expose. The
        // declared alternatives are what makes this actionable, so they are
        // named rather than left for the caller to guess.
        E::InvalidFilter(_) | E::InvalidOrderByField(_) => GraphStoreError::InvalidQuery {
            what: format!("{error}; the projection accepts {}", declared_fields()),
        },
        E::OrderMismatch
        | E::FilterMismatch
        | E::InvalidCursor
        | E::OrderWithCursor
        | E::CursorInvalidBase64
        | E::CursorInvalidJson
        | E::CursorInvalidVersion
        | E::CursorInvalidKeys
        | E::CursorInvalidFields
        | E::CursorInvalidDirection => GraphStoreError::InvalidQuery {
            what: error.to_string(),
        },
        E::Db(_) => {
            tracing::warn!(
                error = %crate::domain::diagnostics::logged(&super::without_server_message(
                    error.to_string(),
                )),
                "the database did not answer a listing"
            );
            GraphStoreError::Unavailable {
                reason: "the database did not answer; the reason is in the gear's log".to_owned(),
            }
        }
        E::ParsingUnavailable(_) => GraphStoreError::Internal(error.to_string()),
    }
}

/// The fields `$filter` and `$orderby` may name, in the order the filter-field
/// schema declares them.
fn declared_fields() -> String {
    use toolkit_odata::filter::FilterField as _;
    let columns = Field::FIELDS
        .iter()
        .map(|f| f.name().to_owned())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{columns}, and `payload/<path>` for the paths the selected types declare in their \
         `index` trait"
    )
}

/// The per-tenant revision and the deployment epoch, read together.
pub async fn revision(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
) -> Result<GraphRevision, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    read_revision(ctx, &conn).await
}

pub async fn read_revision(
    ctx: &StoreCtx<'_>,
    runner: &impl DBRunner,
) -> Result<GraphRevision, GraphStoreError> {
    let rows = graph_meta::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(
            Condition::all().add(
                graph_meta::Column::Key
                    .is_in([graph_meta::KEY_GRAPH_REVISION, graph_meta::KEY_SOURCE_EPOCH]),
            ),
        )
        .all(runner)
        .await
        .map_err(map_scope_err)?;

    // An absent epoch row reads as 1, the same value the write path assumes,
    // so a receipt recorded before an operator ever rotates the epoch is not
    // instantly "from a previous epoch" and therefore expired.
    let mut revision = GraphRevision {
        source_epoch: 1,
        revision: 0,
    };
    for row in rows {
        let value = row.value.as_i64().unwrap_or(0);
        if row.key == graph_meta::KEY_GRAPH_REVISION {
            revision.revision = value;
        } else if row.key == graph_meta::KEY_SOURCE_EPOCH {
            revision.source_epoch = value;
        }
    }
    Ok(revision)
}

/// Open a compound read.
///
/// **Weaker than the contract asks for.** A true repeatable-read snapshot
/// needs one transaction held across the calls that share it, which the
/// sealed runner cannot express: `Db::transaction_ref_mapped` owns the
/// transaction for the duration of one closure. What this returns is the
/// revision observed when the read began; responses are stamped with it, so a
/// caller can detect that two arms disagreed, but the arms are not isolated
/// from a concurrent commit. The capability is declared absent
/// (`StoreCapabilities::snapshots = false`) rather than claimed weakly.
pub async fn begin_read(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
) -> Result<ReadSnapshot, GraphStoreError> {
    Ok(ReadSnapshot {
        id: Uuid::now_v7(),
        revision: revision(store, ctx).await?,
    })
}

/// Resolve producer keys to internal ids. Unknown and unauthorized keys are
/// alike absent from the answer (anti-enumeration).
pub async fn resolve_node_ids(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    keys: &[NodeKey],
) -> Result<Vec<(NodeKey, NodeId)>, GraphStoreError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let rows = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::NodeKey.among(keys.to_vec())))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            node_ident_columns(query).into_model::<NodeIdent>()
        })
        .await
        .map_err(map_scope_err)?;
    Ok(rows.into_iter().map(|r| (r.node_key, r.id)).collect())
}

/// What the store holds of each key's vector, index-aligned with `keys`.
///
/// Scoped like every read: a key outside the caller's scope reads as unknown,
/// so the coordinator embeds it and the write path then refuses it — nothing
/// about another tenant's rows leaks through the skip decision.
pub async fn embedding_state(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    keys: &[NodeKey],
) -> Result<Vec<Option<EmbeddingState>>, GraphStoreError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    // Whether a vector is there, not the vector. This runs once per ingest
    // over every key in the batch, so reading whole rows here meant dragging
    // back a payload and a 384-lane embedding per node to answer three
    // questions about each of them -- and `embedding IS NOT NULL` is the one
    // field of the three that the row does not even have to carry.
    let rows: Vec<StoredVector> = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::NodeKey.among(keys.to_vec())))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            stored_vector_columns(query).into_model::<StoredVector>()
        })
        .await
        .map_err(map_scope_err)?;
    let by_key: BTreeMap<String, EmbeddingState> = rows
        .into_iter()
        .map(|r| {
            (
                r.node_key,
                EmbeddingState {
                    input_hash: r.embedding_input_hash,
                    // A vector without an epoch is stale; no vector, no epoch.
                    vector_epoch: if r.has_vector {
                        r.embedding_epoch
                    } else {
                        None
                    },
                },
            )
        })
        .collect();
    Ok(keys.iter().map(|key| by_key.get(key).cloned()).collect())
}

/// The four values the ingest path needs about a stored vector, named once.
///
/// Reachable from a test for the same reason the ranking projection's list is:
/// the failure this guards against is invisible at the call site. `.all()`
/// returning `node::Model` compiles, runs and answers correctly -- it just
/// drags a payload and a 384-lane embedding back per node, on every ingest,
/// to decide three things and one `IS NOT NULL`.
fn stored_vector_columns(query: sea_orm::Select<node::Entity>) -> sea_orm::Select<node::Entity> {
    query
        .select_only()
        .column(node::Column::NodeKey)
        .column(node::Column::EmbeddingInputHash)
        .column(node::Column::EmbeddingEpoch)
        .column_as(
            Expr::col(node::Column::Embedding).is_not_null(),
            "has_vector",
        )
}

/// What the ingest path needs to know about a stored vector: whether there is
/// one, what it was made from, and which space it belongs to.
#[derive(Debug, sea_orm::FromQueryResult)]
struct StoredVector {
    node_key: String,
    embedding_input_hash: Option<String>,
    embedding_epoch: Option<i64>,
    has_vector: bool,
}

async fn type_names(
    ctx: &StoreCtx<'_>,
    runner: &impl DBRunner,
    ids: impl Iterator<Item = i32>,
) -> Result<BTreeMap<i32, String>, GraphStoreError> {
    let ids: std::collections::BTreeSet<i32> = ids.collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = gts_type::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(gts_type::Column::Id.among(ids)))
        .project_all(runner, |query| {
            type_name_columns(query).into_model::<TypeName>()
        })
        .await
        .map_err(map_scope_err)?;
    Ok(rows.into_iter().map(|r| (r.id, r.gts_type_id)).collect())
}

/// The gear-assigned envelope of a node row (`fr-audit-envelope`).
///
/// `key` repeats `node_key` deliberately: the envelope is the same shape for
/// a node and an edge, and an edge has no key of its own in its body -- the
/// gear derives it. The producer-authored `node_key` stays on the body, where
/// its type declares it, so a document read back can be sent to ingest
/// unchanged.
fn envelope_of_node(model: &node::Model, revision: GraphRevision) -> ElementEnvelope {
    ElementEnvelope {
        tenant_id: model.tenant_id,
        key: model.node_key.clone(),
        created_at: model.created_at,
        created_by: Subject {
            subject_id: model.created_by_subject_id,
            subject_type: model.created_by_subject_type.clone(),
        },
        updated_at: model.updated_at,
        updated_by: Subject {
            subject_id: model.updated_by_subject_id,
            subject_type: model.updated_by_subject_type.clone(),
        },
        deleted_at: model.deleted_at,
        deleted_by: model.deleted_by_subject_id.map(|subject_id| Subject {
            subject_id,
            subject_type: model.deleted_by_subject_type.clone(),
        }),
        version: Some(model.version),
        graph_revision: revision,
    }
}

/// The revision a read observes: the one its compound-read snapshot pinned,
/// or the current one when the read stands alone.
async fn observed_revision(
    ctx: &StoreCtx<'_>,
    runner: &impl DBRunner,
) -> Result<GraphRevision, GraphStoreError> {
    match ctx.snapshot {
        Some(snapshot) => Ok(snapshot.revision),
        None => read_revision(ctx, runner).await,
    }
}

fn to_view(
    model: node::Model,
    has_embedding: bool,
    type_id: String,
    adjacency: Vec<AdjacencyEntry>,
    truncated: bool,
    revision: GraphRevision,
) -> NodeView {
    let envelope = envelope_of_node(&model, revision);
    NodeView {
        node_key: model.node_key,
        type_id,
        name: (!model.name.is_empty()).then_some(model.name),
        payload: Some(model.payload),
        has_embedding,
        labels: Vec::new(),
        adjacency,
        adjacency_truncated: truncated,
        envelope,
    }
}

pub async fn get_node(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    key: &NodeKey,
    adjacency_limit: u32,
) -> Result<NodeView, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let NodeViewRow {
        model,
        has_embedding,
    } = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::NodeKey.eq(key.clone())))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            node_view_columns(query)
                .limit(1)
                .into_model::<NodeViewRow>()
        })
        .await
        .map_err(map_scope_err)?
        .into_iter()
        .next()
        .ok_or(GraphStoreError::NotFound)?;

    // Bidirectional adjacency, one extra row so truncation is observed rather
    // than inferred from a full page.
    let probe = u64::from(adjacency_limit) + 1;
    let outgoing: Vec<EdgeHop> = edge::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(edge::Column::SrcNodeId.eq(model.id)))
        .filter(Condition::all().add(edge::Column::DeletedAt.is_null()))
        .order_by(edge::Column::Id, sea_orm::Order::Asc)
        .limit(probe)
        .project_all(&conn, |query| {
            edge_hop_columns(query).into_model::<EdgeHop>()
        })
        .await
        .map_err(map_scope_err)?;
    let incoming: Vec<EdgeHop> = edge::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(edge::Column::DstNodeId.eq(model.id)))
        .filter(Condition::all().add(edge::Column::DeletedAt.is_null()))
        .order_by(edge::Column::Id, sea_orm::Order::Asc)
        .limit(probe)
        .project_all(&conn, |query| {
            edge_hop_columns(query).into_model::<EdgeHop>()
        })
        .await
        .map_err(map_scope_err)?;

    let truncated = outgoing.len() as u64 > u64::from(adjacency_limit)
        || incoming.len() as u64 > u64::from(adjacency_limit);

    let mut neighbour_ids: Vec<i64> = outgoing
        .iter()
        .map(|e| e.dst_node_id)
        .chain(incoming.iter().map(|e| e.src_node_id))
        .collect();
    neighbour_ids.sort_unstable();
    neighbour_ids.dedup();

    let neighbours = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::Id.among(neighbour_ids)))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            node_typed_columns(query).into_model::<NodeTyped>()
        })
        .await
        .map_err(map_scope_err)?;
    let by_id: BTreeMap<i64, NodeTyped> = neighbours.into_iter().map(|n| (n.id, n)).collect();

    let mut type_ids: Vec<i32> = outgoing
        .iter()
        .chain(incoming.iter())
        .map(|e| e.gts_edge_type_id)
        .chain(by_id.values().map(|n| n.gts_node_type_id))
        .chain(std::iter::once(model.gts_node_type_id))
        .collect();
    type_ids.sort_unstable();
    type_ids.dedup();
    let names = type_names(ctx, &conn, type_ids.iter().copied()).await?;

    let unknown = || String::new();
    let mut adjacency = Vec::new();
    for (edges, side) in [
        (&outgoing, AdjacencySide::Outgoing),
        (&incoming, AdjacencySide::Incoming),
    ] {
        for e in edges.iter().take(adjacency_limit as usize) {
            let neighbour_id = match side {
                AdjacencySide::Outgoing => e.dst_node_id,
                AdjacencySide::Incoming => e.src_node_id,
            };
            // A neighbour the caller cannot see is simply absent — denied and
            // nonexistent are indistinguishable.
            let Some(neighbour) = by_id.get(&neighbour_id) else {
                continue;
            };
            adjacency.push(AdjacencyEntry {
                edge_key: e.edge_key.clone(),
                edge_type_id: names
                    .get(&e.gts_edge_type_id)
                    .cloned()
                    .unwrap_or_else(unknown),
                side,
                neighbor_key: neighbour.node_key.clone(),
                neighbor_type_id: names
                    .get(&neighbour.gts_node_type_id)
                    .cloned()
                    .unwrap_or_else(unknown),
                discriminator: e.discriminator.clone(),
            });
        }
    }

    let type_id = names
        .get(&model.gts_node_type_id)
        .cloned()
        .unwrap_or_else(unknown);
    let revision = observed_revision(ctx, &conn).await?;
    Ok(to_view(
        model,
        has_embedding,
        type_id,
        adjacency,
        truncated,
        revision,
    ))
}

/// The gear-assigned envelope of an edge row (`fr-audit-envelope`).
///
/// `key` is the derived `edge_key`: unlike a node, an edge has no
/// producer-authored key, which is why the envelope carries one at all.
fn envelope_of_edge(model: &edge::Model, revision: GraphRevision) -> ElementEnvelope {
    ElementEnvelope {
        tenant_id: model.tenant_id,
        key: model.edge_key.clone(),
        created_at: model.created_at,
        created_by: Subject {
            subject_id: model.created_by_subject_id,
            subject_type: model.created_by_subject_type.clone(),
        },
        updated_at: model.updated_at,
        updated_by: Subject {
            subject_id: model.updated_by_subject_id,
            subject_type: model.updated_by_subject_type.clone(),
        },
        deleted_at: model.deleted_at,
        deleted_by: model.deleted_by_subject_id.map(|subject_id| Subject {
            subject_id,
            subject_type: model.deleted_by_subject_type.clone(),
        }),
        version: Some(model.version),
        graph_revision: revision,
    }
}

/// One edge with its payload and envelope.
///
/// Both endpoints are re-read under the caller's scope and the edge is
/// reported only if both are visible: the induced authorized subgraph is
/// what a read may show (DESIGN § Authorization Model), and an edge is a
/// statement about two nodes, so seeing it while one endpoint is hidden
/// would leak connectivity the node read refuses to.
pub async fn get_edge(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    key: &EdgeKey,
) -> Result<EdgeView, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let model = edge::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(edge::Column::EdgeKey.eq(key.clone())))
        .filter(Condition::all().add(edge::Column::DeletedAt.is_null()))
        .one(&conn)
        .await
        .map_err(map_scope_err)?
        .ok_or(GraphStoreError::NotFound)?;

    let endpoints = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(
            Condition::all().add(node::Column::Id.is_in([model.src_node_id, model.dst_node_id])),
        )
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            node_ident_columns(query).into_model::<NodeIdent>()
        })
        .await
        .map_err(map_scope_err)?;
    let by_id: BTreeMap<i64, NodeIdent> = endpoints.into_iter().map(|n| (n.id, n)).collect();
    let (Some(src), Some(dst)) = (by_id.get(&model.src_node_id), by_id.get(&model.dst_node_id))
    else {
        return Err(GraphStoreError::NotFound);
    };

    let names = type_names(ctx, &conn, std::iter::once(model.gts_edge_type_id)).await?;
    let revision = observed_revision(ctx, &conn).await?;
    let envelope = envelope_of_edge(&model, revision);
    Ok(EdgeView {
        edge_key: model.edge_key.clone(),
        edge_type_id: names
            .get(&model.gts_edge_type_id)
            .cloned()
            .unwrap_or_default(),
        src: src.node_key.clone(),
        dst: dst.node_key.clone(),
        discriminator: model.discriminator.clone(),
        payload: Some(model.payload.clone()),
        envelope,
    })
}

/// The most edge keys one payload statement carries.
const EDGE_PAYLOAD_CHUNK: usize = 1000;

/// The payloads of listed edges by storage id, under the scope. The listing
/// already checked both endpoints of each are visible.
pub async fn listed_edge_payloads(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    ids: &[i64],
) -> Result<BTreeMap<i64, serde_json::Value>, GraphStoreError> {
    let mut found = BTreeMap::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    for chunk in ids.chunks(EDGE_PAYLOAD_CHUNK) {
        let rows: Vec<ListedEdgePayload> = edge::Entity::find()
            .secure()
            .scope_with(ctx.scope)
            .filter(Condition::all().add(edge::Column::Id.among(chunk.to_vec())))
            .filter(Condition::all().add(edge::Column::DeletedAt.is_null()))
            .project_all(&conn, |query| {
                listed_edge_payload_columns(query).into_model::<ListedEdgePayload>()
            })
            .await
            .map_err(map_scope_err)?;
        found.extend(rows.into_iter().map(|row| (row.id, row.payload)));
    }
    Ok(found)
}

/// The payloads of the live edges named, under the scope. The caller -- a
/// traversal -- already checked both endpoints of each are visible.
pub async fn edge_payloads(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    keys: &[EdgeKey],
) -> Result<BTreeMap<EdgeKey, serde_json::Value>, GraphStoreError> {
    let mut found = BTreeMap::new();
    if keys.is_empty() {
        return Ok(found);
    }
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    for chunk in keys.chunks(EDGE_PAYLOAD_CHUNK) {
        let rows: Vec<EdgePayload> = edge::Entity::find()
            .secure()
            .scope_with(ctx.scope)
            .filter(Condition::all().add(edge::Column::EdgeKey.among(chunk.to_vec())))
            .filter(Condition::all().add(edge::Column::DeletedAt.is_null()))
            .project_all(&conn, |query| {
                edge_payload_columns(query).into_model::<EdgePayload>()
            })
            .await
            .map_err(map_scope_err)?;
        found.extend(rows.into_iter().map(|row| (row.edge_key, row.payload)));
    }
    Ok(found)
}

/// The types of a resolved set by interned id, or `None` for "any type".
///
/// The names come with the ids: a statement narrowed to these types returns
/// no other, so the page's names are here already and are not read again.
async fn interned_types(
    ctx: &StoreCtx<'_>,
    conn: &impl DBRunner,
    set: Option<&graph_storage_sdk::models::TypeIdSet>,
) -> Result<Option<BTreeMap<i32, String>>, GraphStoreError> {
    let Some(set) = set else {
        return Ok(None);
    };
    let names: Vec<String> = set.0.iter().cloned().collect();
    let rows = gts_type::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(gts_type::Column::GtsTypeId.among(names)))
        .project_all(conn, |select| {
            type_name_columns(select).into_model::<TypeName>()
        })
        .await
        .map_err(map_scope_err)?;
    Ok(Some(
        rows.into_iter()
            .map(|row| (row.id, row.gts_type_id))
            .collect(),
    ))
}

/// One page of the live edges whose both endpoints are among the named nodes,
/// in edge-id order.
///
/// The keys resolve under the scope first, and both ends of every edge are
/// matched against the ids that came back, so an edge with a hidden or
/// tombstoned end cannot be on the page: the edge read's rule, without a
/// second endpoint read. The planner drives the statement from one end's
/// index and filters the other; on 1.5 million edges it took under 50 ms for
/// a set of 1 000 nodes with 6 000 edges among them, whatever the position.
pub async fn list_edges_among(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    query: &EdgesAmongQuery,
) -> Result<EdgesAmongPage, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let keys: BTreeMap<i64, String> = if query.node_keys.is_empty() {
        BTreeMap::new()
    } else {
        node::Entity::find()
            .secure()
            .scope_with(ctx.scope)
            .filter(Condition::all().add(node::Column::NodeKey.among(query.node_keys.clone())))
            .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
            .project_all(&conn, |select| {
                node_ident_columns(select).into_model::<NodeIdent>()
            })
            .await
            .map_err(map_scope_err)?
            .into_iter()
            .map(|ident| (ident.id, ident.node_key))
            .collect()
    };
    let types = interned_types(ctx, &conn, query.edge_types.as_ref()).await?;
    if keys.is_empty() || types.as_ref().is_some_and(BTreeMap::is_empty) {
        return Ok(EdgesAmongPage {
            items: Vec::new(),
            more: false,
            revision: observed_revision(ctx, &conn).await?,
        });
    }

    let ids: Vec<i64> = keys.keys().copied().collect();
    let mut select = edge::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(
            Condition::all()
                .add(edge::Column::SrcNodeId.among(ids.clone()))
                .add(edge::Column::DstNodeId.among(ids)),
        )
        .filter(Condition::all().add(edge::Column::DeletedAt.is_null()));
    if let Some(after) = query.after {
        select = select.filter(Condition::all().add(edge::Column::Id.gt(after)));
    }
    if let Some(types) = &types {
        select = select
            .filter(Condition::all().add(edge::Column::GtsEdgeTypeId.among(types.keys().copied())));
    }
    if !query.discriminators.is_empty() {
        select = select.filter(
            Condition::all().add(edge::Column::Discriminator.among(query.discriminators.clone())),
        );
    }
    let limit = Ord::max(query.limit, 1);
    let mut rows: Vec<ListedEdge> = select
        .order_by(edge::Column::Id, sea_orm::Order::Asc)
        .limit(u64::from(limit) + 1)
        .project_all(&conn, |select| {
            listed_edge_columns(select).into_model::<ListedEdge>()
        })
        .await
        .map_err(map_scope_err)?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);

    let names = match types {
        Some(names) => names,
        None => type_names(ctx, &conn, rows.iter().map(|row| row.gts_edge_type_id)).await?,
    };
    let items = rows
        .into_iter()
        .filter_map(|row| {
            Some((
                row.id,
                EdgeRef {
                    src: keys.get(&row.src_node_id)?.clone(),
                    dst: keys.get(&row.dst_node_id)?.clone(),
                    edge_key: row.edge_key,
                    edge_type_id: names
                        .get(&row.gts_edge_type_id)
                        .cloned()
                        .unwrap_or_default(),
                    discriminator: row.discriminator,
                    payload: None,
                },
            ))
        })
        .collect();
    Ok(EdgesAmongPage {
        items,
        more,
        revision: observed_revision(ctx, &conn).await?,
    })
}

/// One page of the live edges incident to a live node, in edge-id order.
///
/// The page scans `limit` edges past `after` and returns those whose both
/// endpoints are visible under the scope, the edge read's rule; one row more
/// is read to know whether another page exists. A hidden endpoint therefore
/// shortens a page without ending the listing, and the position moves past
/// the edge either way.
pub async fn list_node_edges(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    query: &NodeEdgesQuery,
) -> Result<NodeEdgesPage, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let node = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::NodeKey.eq(query.node_key.clone())))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |select| {
            node_ident_columns(select).into_model::<NodeIdent>()
        })
        .await
        .map_err(map_scope_err)?
        .into_iter()
        .next()
        .ok_or(GraphStoreError::NotFound)?;

    let types = interned_types(ctx, &conn, query.edge_types.as_ref()).await?;
    if types.as_ref().is_some_and(BTreeMap::is_empty) {
        return Ok(NodeEdgesPage {
            items: Vec::new(),
            next_after: None,
            revision: observed_revision(ctx, &conn).await?,
        });
    }

    // One ordered statement per side, merged by id: an `OR` across the two
    // endpoint columns cannot use either paging index for the ordering, and
    // the planner then walks the primary key (m0013). The first `limit + 1`
    // rows of the union are among the first `limit + 1` of each side.
    let limit = Ord::max(query.limit, 1);
    let fetch = u64::from(limit) + 1;
    let sides: &[edge::Column] = match query.direction {
        Direction::Outgoing => &[edge::Column::SrcNodeId],
        Direction::Incoming => &[edge::Column::DstNodeId],
        Direction::Either => &[edge::Column::SrcNodeId, edge::Column::DstNodeId],
    };
    // Ids first, payloads after. Each side reads `limit + 1` rows and the merge
    // keeps at most `limit`, so reading whole rows here would fetch up to
    // twice the page's payloads for `either` -- past the
    // `edge_list_max_page x item_max_bytes` the startup check in `config.rs`
    // sizes a page at. Only the ids that land on the page are read in full.
    let mut ids: Vec<i64> = Vec::new();
    for side in sides {
        let mut select = edge::Entity::find()
            .secure()
            .scope_with(ctx.scope)
            .filter(Condition::all().add(side.eq(node.id)))
            .filter(Condition::all().add(edge::Column::DeletedAt.is_null()));
        if let Some(after) = query.after {
            select = select.filter(Condition::all().add(edge::Column::Id.gt(after)));
        }
        if let Some(types) = &types {
            select = select.filter(
                Condition::all().add(edge::Column::GtsEdgeTypeId.among(types.keys().copied())),
            );
        }
        if !query.discriminators.is_empty() {
            select = select.filter(
                Condition::all()
                    .add(edge::Column::Discriminator.among(query.discriminators.clone())),
            );
        }
        ids.extend(
            select
                .order_by(edge::Column::Id, sea_orm::Order::Asc)
                .limit(fetch)
                .project_all(&conn, |query| edge_id_columns(query).into_model::<EdgeId>())
                .await
                .map_err(map_scope_err)?
                .into_iter()
                .map(|row| row.id),
        );
    }
    // A self-loop is on both sides.
    ids.sort_unstable();
    ids.dedup();
    let more = ids.len() > limit as usize;
    ids.truncate(limit as usize);
    let next_after = if more { ids.last().copied() } else { None };
    // An edge tombstoned between the two reads is simply not on the page; the
    // position still moves past it.
    let rows: Vec<edge::Model> = if ids.is_empty() {
        Vec::new()
    } else {
        edge::Entity::find()
            .secure()
            .scope_with(ctx.scope)
            .filter(Condition::all().add(edge::Column::Id.among(ids)))
            .filter(Condition::all().add(edge::Column::DeletedAt.is_null()))
            .order_by(edge::Column::Id, sea_orm::Order::Asc)
            .all(&conn)
            .await
            .map_err(map_scope_err)?
    };

    let mut endpoint_ids: Vec<i64> = rows
        .iter()
        .flat_map(|row| [row.src_node_id, row.dst_node_id])
        .collect();
    endpoint_ids.sort_unstable();
    endpoint_ids.dedup();
    let keys: BTreeMap<i64, String> = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::Id.among(endpoint_ids)))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |select| {
            node_ident_columns(select).into_model::<NodeIdent>()
        })
        .await
        .map_err(map_scope_err)?
        .into_iter()
        .map(|ident| (ident.id, ident.node_key))
        .collect();

    let names = match types {
        Some(names) => names,
        None => type_names(ctx, &conn, rows.iter().map(|row| row.gts_edge_type_id)).await?,
    };
    let revision = observed_revision(ctx, &conn).await?;
    let items = rows
        .iter()
        .filter_map(|row| {
            let src = keys.get(&row.src_node_id)?;
            let dst = keys.get(&row.dst_node_id)?;
            Some(EdgeView {
                edge_key: row.edge_key.clone(),
                edge_type_id: names
                    .get(&row.gts_edge_type_id)
                    .cloned()
                    .unwrap_or_default(),
                src: src.clone(),
                dst: dst.clone(),
                discriminator: row.discriminator.clone(),
                payload: Some(row.payload.clone()),
                envelope: envelope_of_edge(row, revision),
            })
        })
        .collect();
    Ok(NodeEdgesPage {
        items,
        next_after,
        revision,
    })
}

pub async fn hydrate_nodes(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    ids: &[NodeId],
) -> Result<Vec<NodeView>, GraphStoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let rows = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::Id.among(ids.to_vec())))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            node_view_columns(query).into_model::<NodeViewRow>()
        })
        .await
        .map_err(map_scope_err)?;

    let names = type_names(ctx, &conn, rows.iter().map(|r| r.model.gts_node_type_id)).await?;

    // Preserve the caller's order — the walk's order is deterministic and
    // callers rely on seeds coming first.
    let revision = observed_revision(ctx, &conn).await?;
    let mut by_id: BTreeMap<i64, NodeViewRow> = rows.into_iter().map(|r| (r.model.id, r)).collect();
    let mut views = Vec::new();
    for id in ids {
        if let Some(NodeViewRow {
            model,
            has_embedding,
        }) = by_id.remove(id)
        {
            let type_id = names
                .get(&model.gts_node_type_id)
                .cloned()
                .unwrap_or_default();
            views.push(to_view(
                model,
                has_embedding,
                type_id,
                Vec::new(),
                false,
                revision,
            ));
        }
    }
    Ok(views)
}

/// Each live node's type, from the narrow row: what a type-filtered read asks
/// before it hydrates anything.
pub async fn node_types(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    ids: &[NodeId],
) -> Result<Vec<(NodeId, String)>, GraphStoreError> {
    Ok(typed_nodes(store, ctx, ids)
        .await?
        .into_iter()
        .map(|(row, type_id)| (row.id, type_id))
        .collect())
}

/// Each live node's key and type, from the same narrow row.
pub async fn node_refs(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    ids: &[NodeId],
) -> Result<Vec<NodeRef>, GraphStoreError> {
    Ok(typed_nodes(store, ctx, ids)
        .await?
        .into_iter()
        .map(|(row, type_id)| NodeRef {
            node_key: row.node_key,
            type_id,
        })
        .collect())
}

/// The narrow row of each live node named, with its type's name.
async fn typed_nodes(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    ids: &[NodeId],
) -> Result<Vec<(NodeTyped, String)>, GraphStoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let rows = node::Entity::find()
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::Id.among(ids.to_vec())))
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()))
        .project_all(&conn, |query| {
            node_typed_columns(query).into_model::<NodeTyped>()
        })
        .await
        .map_err(map_scope_err)?;
    let names = type_names(ctx, &conn, rows.iter().map(|row| row.gts_node_type_id)).await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let name = names.get(&row.gts_node_type_id)?.clone();
            Some((row, name))
        })
        .collect())
}

/// The types a listing is narrowed to: what each lets a query name, and what
/// each is called.
struct SelectedTypes {
    declared_kinds: Vec<BTreeMap<String, crate::domain::ontology::ScalarKind>>,
    names: BTreeMap<i32, String>,
}

impl SelectedTypes {
    fn admitted_paths(&self) -> BTreeMap<String, crate::domain::ontology::ScalarKind> {
        crate::domain::projection::admitted_paths(&self.declared_kinds)
    }
}

/// The scoped, tombstone-free node select a listing reads, narrowed to its
/// type set, with the payload paths each selected type declares.
async fn listing_select(
    ctx: &StoreCtx<'_>,
    conn: &impl DBRunner,
    type_set: Option<&graph_storage_sdk::models::TypeIdSet>,
    with_payload: bool,
) -> Result<
    (
        toolkit_db::secure::SecureSelect<node::Entity, toolkit_db::secure::Scoped>,
        Option<SelectedTypes>,
    ),
    GraphStoreError,
> {
    let mut select = crate::infra::projections::node_listing_select(with_payload)
        .secure()
        .scope_with(ctx.scope)
        .filter(Condition::all().add(node::Column::DeletedAt.is_null()));

    // The selected types, with the payload paths each declares: the interned
    // ids narrow the statement, the declarations decide what `$filter` and
    // `$orderby` may name (ADR-0003).
    let mut selected = None;
    if let Some(set) = type_set {
        let names: Vec<String> = set.0.iter().cloned().collect();
        let types = gts_type::Entity::find()
            .secure()
            .scope_with(ctx.scope)
            .filter(Condition::all().add(gts_type::Column::GtsTypeId.among(names)))
            .project_all(conn, |query| {
                type_traits_columns(query).into_model::<TypeTraits>()
            })
            .await
            .map_err(map_scope_err)?;
        let ids: Vec<i32> = types.iter().map(|t| t.id).collect();
        selected = Some(SelectedTypes {
            declared_kinds: types
                .iter()
                .map(|t| super::types::index_kinds_from_json(&t.effective_traits))
                .collect(),
            names: types.into_iter().map(|t| (t.id, t.gts_type_id)).collect(),
        });
        select = select.filter(Condition::all().add(node::Column::GtsNodeTypeId.among(ids)));
    }

    Ok((select, selected))
}

pub async fn project_table(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    req: ProjectionRequest,
) -> Result<OdataPage<NodeRow>, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let returned = crate::domain::projection::selects_payload(&req.query);
    let read = returned || crate::domain::projection::orders_by_payload(&req.query);
    let (select, selected) = listing_select(ctx, &conn, req.type_set.as_ref(), read).await?;

    // The listing's identity, and the cursor's claim to continue it. Both
    // paths below mint a cursor from `filter_hash` and compare an incoming
    // one against it (the platform pager only when both are present, the
    // payload path on the whole `Option`), so the field is set here to what
    // the cursor is bound to -- the filter *and* the selected types -- and
    // checked once for both. Computed from what the request holds rather
    // than trusted as given: the service stamps the same value first
    // (`admission::bind_listing_to_cursor`), and a caller that reaches the
    // store directly with a filter and no hash is held to the same rule.
    let identity = crate::domain::admission::listing_identity(
        req.query.filter.as_deref(),
        req.type_set.as_ref(),
    );
    if let Some(cursor) = &req.query.cursor
        && cursor.f != identity
    {
        return Err(GraphStoreError::InvalidQuery {
            what: "the cursor was minted under a different $filter or type set".to_owned(),
        });
    }
    let mut req = req;
    req.query.filter_hash = identity;

    if crate::domain::projection::mentions_payload(&req.query) {
        let admitted = selected.as_ref().map(SelectedTypes::admitted_paths);
        let page = project_over_payload(store, &conn, select, &req, admitted.as_ref()).await?;
        return rows_to_page(ctx, &conn, page, selected, returned).await;
    }

    // Interned type ids are not carried on the row, so the names are resolved
    // for the page that comes back rather than joined per row.
    let page = paginate_odata::<Field, NodeODataMapper, _, node::Model, _, _>(
        select,
        &conn,
        &req.query,
        ("node_key", SortDir::Asc),
        LimitCfg {
            default: u64::from(store.config().projection_max_page),
            max: u64::from(store.config().projection_max_page),
        },
        |model| model,
    )
    .await
    .map_err(|error| map_odata_err(&error))?;

    rows_to_page(ctx, &conn, page, selected, returned).await
}

/// How many rows `project_table` lists for `req`, up to `max`.
///
/// The same select and the same `$filter` as the listing -- the platform's
/// column filter or the gear's payload plan, whichever the listing would use
/// -- so the count cannot disagree with the pages. The database counts at
/// most `max + 1` matching rows (`count_bound`), and one row comes back: the
/// bound makes its cost a function of configuration rather than of the
/// tenant's size, and nothing per row crosses the wire.
pub async fn count_table(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    req: ProjectionRequest,
    max: u64,
) -> Result<graph_storage_sdk::models::NodeCount, GraphStoreError> {
    let conn = store.db().conn().map_err(|error| map_db_error(&error))?;
    let (mut select, selected) = listing_select(ctx, &conn, req.type_set.as_ref(), false).await?;
    let invalid = |what: String| GraphStoreError::InvalidQuery { what };

    if crate::domain::projection::mentions_payload(&req.query) {
        let admitted = selected.as_ref().map(SelectedTypes::admitted_paths);
        let plan = crate::domain::projection::plan(&req.query, admitted.as_ref())
            .map_err(|error| invalid(error.0))?;
        if let Some(predicate) = &plan.filter {
            select = select.filter(crate::infra::store::projection::condition(predicate));
        }
    } else if let Some(filter) = &req.query.filter {
        let node = toolkit_odata::filter::convert_expr_to_filter_node::<Field>(filter)
            .map_err(|error| invalid(error.to_string()))?;
        let condition = toolkit_db::odata::sea_orm_filter::filter_node_to_condition::<
            Field,
            NodeODataMapper,
        >(&node)
        .map_err(invalid)?;
        select = select.filter(condition);
    }

    let seen = count_bound(select, max)
        .count(&conn)
        .await
        .map_err(map_scope_err)?;
    Ok(graph_storage_sdk::models::NodeCount {
        count: std::cmp::Ord::min(seen, max),
        capped: seen > max,
        revision: observed_revision(ctx, &conn).await?,
    })
}

/// The statement a count runs: the listing's select, limited to `max + 1`
/// rows. `SecureSelect::count` is `SeaORM`'s `PaginatorTrait::count`, which
/// wraps the select as it is in `SELECT COUNT(*) FROM (...)` and keeps its
/// `LIMIT` (it clears only the ordering), so the database stops at the bound
/// and answers one number. One past `max` is what tells "exactly `max`" from
/// "more than `max`".
fn count_bound(
    select: toolkit_db::secure::SecureSelect<node::Entity, toolkit_db::secure::Scoped>,
    max: u64,
) -> toolkit_db::secure::SecureSelect<node::Entity, toolkit_db::secure::Scoped> {
    select.limit(max.saturating_add(1))
}

/// The projection when a payload path is named: the shared plan rendered by
/// `store::projection`, in the platform pager's statement shape.
async fn project_over_payload(
    store: &PgGraphStore,
    conn: &impl DBRunner,
    select: toolkit_db::secure::SecureSelect<node::Entity, toolkit_db::secure::Scoped>,
    req: &ProjectionRequest,
    admitted: Option<&BTreeMap<String, crate::domain::ontology::ScalarKind>>,
) -> Result<OdataPage<node::Model>, GraphStoreError> {
    use crate::domain::projection as plan;
    use crate::infra::store::projection as sql;

    let invalid = |what: String| GraphStoreError::InvalidQuery { what };

    let plan = plan::plan(&req.query, admitted).map_err(|error| invalid(error.0))?;

    let max = u64::from(store.config().projection_max_page);
    let limit = req.query.limit.unwrap_or(max).clamp(1, max);

    if let Some(cursor) = &req.query.cursor {
        if cursor.d == "bwd" {
            return Err(invalid(
                "backward paging is not available over a payload ordering".to_owned(),
            ));
        }
        // The listing's identity (filter and type set) was checked by
        // `project_table` for both paths. What is left is the *ordering*. A
        // keyset cursor carries one value
        // per ordering term, and the statement compares them positionally
        // against the terms of the current plan — so a cursor minted under
        // `$orderby=name` and replayed under `$orderby=payload/score` of the
        // same arity would compare a score against a name. The identity
        // does not catch it: the filter can be identical while the ordering
        // is not. Neither half of the pair is optional, which is why this is
        // checked rather than clamped: there is no page the caller could
        // sensibly be given.
        if cursor.s != sql::signed_tokens(&plan) {
            return Err(invalid(
                "the cursor was minted under a different $orderby".to_owned(),
            ));
        }
    }

    let mut statement = select;
    if let Some(predicate) = &plan.filter {
        statement = statement.filter(sql::condition(predicate));
    }
    if let Some(cursor) = &req.query.cursor {
        statement = statement.filter(sql::keyset(&plan, cursor).map_err(invalid)?);
    }
    for (expr, order) in sql::order_terms(&plan) {
        statement = statement.order_by(expr, order);
    }
    statement = statement.limit(limit + 1);

    let mut rows = statement.all(conn).await.map_err(map_scope_err)?;
    let has_more = rows.len() as u64 > limit;
    if has_more {
        rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    }

    let next_cursor = match (has_more, rows.last()) {
        (true, Some(last)) => {
            let keys = sql::cursor_keys(last, &plan)
                .map_err(|error| GraphStoreError::Corrupt { reason: error })?;
            let cursor = toolkit_odata::CursorV1 {
                k: keys,
                o: plan.order.first().map_or(SortDir::Asc, |t| t.dir),
                s: sql::signed_tokens(&plan),
                f: req.query.filter_hash.clone(),
                d: "fwd".to_owned(),
            };
            Some(cursor.encode().map_err(|error| GraphStoreError::Corrupt {
                reason: format!("cannot encode the continuation token: {error}"),
            })?)
        }
        _ => None,
    };

    Ok(OdataPage {
        items: rows,
        page_info: toolkit_odata::page::PageInfo {
            next_cursor,
            prev_cursor: None,
            limit,
        },
    })
}

/// Rows to the page the SDK reports, with type names resolved once per page
/// and the observed revision on every envelope.
async fn rows_to_page(
    ctx: &StoreCtx<'_>,
    conn: &impl DBRunner,
    page: OdataPage<node::Model>,
    selected: Option<SelectedTypes>,
    with_payload: bool,
) -> Result<OdataPage<NodeRow>, GraphStoreError> {
    // The page wrapper is the platform's `toolkit_odata::Page`, which carries
    // items and cursors and nothing else -- so the revision this projection
    // observed rides on each row's envelope or is not reported at all
    // (PRD § fr-tabular-projection).
    let revision = observed_revision(ctx, conn).await?;

    let names = match selected {
        Some(types) => types.names,
        None => type_names(ctx, conn, page.items.iter().map(|m| m.gts_node_type_id)).await?,
    };

    Ok(OdataPage {
        items: page
            .items
            .into_iter()
            .map(|m| NodeRow {
                type_id: names.get(&m.gts_node_type_id).cloned().unwrap_or_default(),
                envelope: envelope_of_node(&m, revision),
                node_key: m.node_key,
                name: (!m.name.is_empty()).then_some(m.name),
                payload: with_payload.then_some(m.payload),
            })
            .collect(),
        page_info: page.page_info,
    })
}

#[cfg(test)]
mod tests {
    use super::{count_bound, map_odata_err, node, stored_vector_columns};

    /// A count is bounded in the database: the statement it counts over
    /// carries `LIMIT max + 1`. The answer would be the same without it --
    /// `count_table` clamps to `max` -- so only the statement shows the
    /// difference between counting the bound and counting the tenant.
    #[test]
    fn a_count_stops_one_row_past_its_ceiling() {
        use sea_orm::{EntityTrait, QueryTrait};
        use toolkit_db::secure::SecureEntityExt;

        let scope = toolkit_security::AccessScope::for_tenant(uuid::Uuid::nil());
        let sql = count_bound(node::Entity::find().secure().scope_with(&scope), 10_000)
            .into_inner()
            .build(sea_orm::DatabaseBackend::Postgres)
            .to_string();
        assert!(sql.contains("LIMIT 10001"), "{sql}");
    }

    /// The embedding-state statement does not read the wide columns.
    ///
    /// Asserted on the rendered SQL rather than trusted. This runs once per
    /// ingest over every key in the batch, so a regression here is paid on
    /// every write, and it is the kind that looks identical from the call
    /// site: the answer is still correct, it just costs a payload and a
    /// vector per node to produce.
    #[test]
    fn the_embedding_state_statement_reads_four_values_and_no_more() {
        use sea_orm::{EntityTrait, QueryTrait};

        let sql = stored_vector_columns(node::Entity::find())
            .build(sea_orm::DatabaseBackend::Postgres)
            .to_string();
        assert!(
            !sql.contains("payload") && !sql.contains("search_text"),
            "embedding state must not read the wide columns: {sql}"
        );
        // The vector itself is named only inside `IS NOT NULL`, never
        // selected: that is the difference between asking whether there is
        // one and fetching it.
        assert!(
            sql.contains("IS NOT NULL"),
            "presence is asked of the server, not decided here: {sql}"
        );
        for needed in ["node_key", "embedding_input_hash", "embedding_epoch"] {
            assert!(
                sql.contains(needed),
                "embedding state needs `{needed}`: {sql}"
            );
        }
    }

    /// The server's failures are not the caller's (gears-rust #5789): a
    /// database error is `Unavailable` and carries none of the driver's text,
    /// while a bad cursor stays an invalid query.
    #[test]
    fn a_database_error_in_a_listing_is_unavailable() {
        use graph_storage_sdk::plugin_api::GraphStoreError as G;
        use toolkit_odata::Error as E;

        match map_odata_err(&E::Db("connection reset by peer".to_owned())) {
            G::Unavailable { reason } => assert!(!reason.contains("reset"), "{reason}"),
            other => panic!("a database error is unavailable: {other:?}"),
        }
        assert!(matches!(
            map_odata_err(&E::ParsingUnavailable("x")),
            G::Internal(_)
        ));
        assert!(matches!(
            map_odata_err(&E::InvalidCursor),
            G::InvalidQuery { .. }
        ));
    }
}

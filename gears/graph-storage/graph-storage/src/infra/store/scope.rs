//! Scope replacement: removing the static content a re-import no longer names
//! (`cpt-cf-graph-storage-fr-scope-replace`).
//!
//! A scope is `(attribute, value)` over a payload field — `repository =
//! acme/infra` — and a replacement says "this batch is the whole of that
//! scope now". What it removes is bounded three ways, and every one of them
//! is the reason the feature exists rather than a detail of it:
//!
//! - **Only scope-managed types.** The `scope_managed` trait is declared per
//!   type and defaults to true; a type that sets it false (the phantom
//!   family, anything a producer marks) is never removed by another
//!   producer's re-sync.
//! - **Only what the batch did not re-supply.** Membership is the payload
//!   attribute, so a node the batch wrote is by definition still in the
//!   scope.
//! - **Never live analysis-originated content.** Static edges go first, then
//!   only those nodes that have no incident edge left. A node still
//!   referenced by a live analysis edge stays, because the conclusion drawn
//!   about it must survive the re-import of the thing it was drawn about —
//!   that is `principle-provenance-survives-resync`, and the foreign key would
//!   refuse the delete anyway. An analysis edge already tombstoned, incident
//!   to a departing node, goes with the node (below).
//!
//! Removal is a **hard delete**, not a tombstone, and that is deliberate: a
//! tombstoned node key is not reusable before purge (Soft Delete Contract), so
//! tombstoning here would make the next import of the same object a conflict —
//! the opposite of what a replacement is for.

use graph_storage_sdk::plugin_api::GraphStoreError;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};
use std::collections::BTreeSet;
use toolkit_db::secure::{DBRunner, SecureDeleteExt, SecureEntityExt};

use crate::infra::projections::{
    EndpointPair, NodeIdent, TypeMeta, endpoint_pair_columns, node_ident_columns, type_meta_columns,
};
use crate::infra::storage::entity::{edge, gts_type, node};
use crate::infra::storage::members::Members as _;
use crate::infra::store::map_scope_err;
use crate::infra::store::types::traits_from_json;

/// The characters a scope attribute may use.
///
/// It is rendered into the extraction expression as a literal, exactly like a
/// declared `index` path, so the alphabet is closed here rather than escaped
/// there.
pub(crate) fn plain(attribute: &str) -> bool {
    !attribute.is_empty()
        && attribute.len() <= 128
        && attribute
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// A node's membership in the scope `attribute = value`.
///
/// Asked as containment so the payload GIN index (`idx_node_payload`,
/// `jsonb_path_ops`) serves it: `payload #>> '{attr}' = value` has no index
/// to use, and every replacement scanned the tenant's managed nodes -- one
/// scan per record for a consumer that replaces per subject. The two agree
/// for the string a scope value is; `#>>` also matched a number that renders
/// the same, which is not membership in `attr = "42"`. A replacement's value
/// is a string; a scope purge also asks by a number or a boolean. Public so the plan
/// test asks about this predicate, not a copy of it.
#[must_use]
pub fn membership(
    attribute: &str,
    value: impl Into<serde_json::Value>,
) -> sea_orm::sea_query::SimpleExpr {
    let mut probe = serde_json::Map::new();
    probe.insert(attribute.to_owned(), value.into());
    Expr::cust_with_values("payload @> $1", [serde_json::Value::Object(probe)])
}

/// The scope's static edges that the batch did not declare.
///
/// Public, like [`incident_edges`], so the plan test asks about the condition
/// a replacement deletes by, not a copy of it.
#[must_use]
pub fn abandoned_edges(
    static_edges: &[i32],
    attribute: &str,
    value: &str,
    declared_edges: &BTreeSet<String>,
) -> Condition {
    Condition::all()
        .add(edge::Column::GtsEdgeTypeId.among(static_edges.iter().copied()))
        .add(edge::Column::ScopeAttribute.eq(attribute.to_owned()))
        .add(edge::Column::ScopeValue.eq(value.to_owned()))
        .add(edge::Column::EdgeKey.not_among(declared_edges.iter().cloned()))
}

/// The static edges incident to a departing node, whoever declared them: the
/// endpoint is going, so the edge cannot stay.
#[must_use]
pub fn incident_edges(static_edges: &[i32], stale_ids: &[i64]) -> Condition {
    Condition::all()
        .add(edge::Column::GtsEdgeTypeId.among(static_edges.iter().copied()))
        .add(
            Condition::any()
                .add(edge::Column::SrcNodeId.among(stale_ids.iter().copied()))
                .add(edge::Column::DstNodeId.among(stale_ids.iter().copied())),
        )
}

/// Which interned type ids are scope-managed nodes, and which are static
/// edges.
struct ScopedTypes {
    managed_nodes: Vec<i32>,
    static_edges: Vec<i32>,
}

async fn scoped_types(
    scope: &toolkit_security::AccessScope,
    tx: &impl DBRunner,
) -> Result<ScopedTypes, GraphStoreError> {
    let rows = gts_type::Entity::find()
        .secure()
        .scope_with(scope)
        .project_all(tx, |query| {
            type_meta_columns(query).into_model::<TypeMeta>()
        })
        .await
        .map_err(map_scope_err)?;

    let mut managed_nodes = Vec::new();
    let mut static_edges = Vec::new();
    for row in rows {
        let traits = traits_from_json(&row.effective_traits);
        match row.kind.as_str() {
            "node" if traits.scope_managed => managed_nodes.push(row.id),
            // The edge families: `static` content is re-derived by a re-sync,
            // `analysis` is a conclusion and survives it.
            "edge" if traits.family.as_deref() == Some("static") => static_edges.push(row.id),
            _ => {}
        }
    }
    Ok(ScopedTypes {
        managed_nodes,
        static_edges,
    })
}

/// Remove the scope's static content that this batch did not re-supply.
///
/// Runs *after* the batch's own writes, inside the same transaction and under
/// the fence row's lock: "absent from the submitted batch" can only be decided
/// once the batch is in.
pub(crate) async fn remove_stale(
    scope: &toolkit_security::AccessScope,
    tx: &impl DBRunner,
    attribute: &str,
    value: &str,
    written: &BTreeSet<String>,
    declared_edges: &BTreeSet<String>,
) -> Result<(u64, u64), GraphStoreError> {
    if !plain(attribute) {
        return Err(GraphStoreError::InvalidQuery {
            what: format!(
                "scope attribute `{attribute}` is not a plain payload field name \
                 (`[A-Za-z0-9_.-]`, at most 128 characters)"
            ),
        });
    }
    let types = scoped_types(scope, tx).await?;

    // No managed node type means no node of this scope can be stale -- but
    // it does not mean nothing is. Edge ownership is recorded on the edge
    // row itself, by scope attribute and value, not derived from any node
    // type being managed, so the edge half below must run either way. This
    // used to return `(0, 0)` here, before the edge block.
    //
    // As it stands that branch is not reachable: the abstract base node
    // types are themselves scope-managed and are registered in any tenant
    // an edge can exist in, since an edge needs endpoints and every endpoint
    // type derives from them. So the return encoded an assumption that
    // happens to hold rather than one that must -- and the day a tenant can
    // hold edges without a managed node type, it would silently stop
    // removing them. The node half is skipped; the edge half never is.
    let member = || membership(attribute, value);
    let stale_ids: Vec<i64> = if types.managed_nodes.is_empty() {
        Vec::new()
    } else {
        // Tombstoned members included: a tombstone keeps its payload, search
        // text and vector, and a replacement -- an empty one above all -- is
        // the scope's erasure (gears-rust #5194). A tombstoned key cannot be
        // in `written`: ingest refuses it.
        //
        // Two statements, live and tombstoned, because every index that
        // serves this query is partial on `deleted_at` (m0005 and m0001 on
        // `IS NULL`, m0012 on `IS NOT NULL`), and PostgreSQL uses a partial
        // index only for a query that states its condition. One statement
        // without it read every node of the tenant, under the scope's lock.
        let mut candidates: Vec<NodeIdent> = Vec::new();
        for tombstoned in [false, true] {
            let state = if tombstoned {
                node::Column::DeletedAt.is_not_null()
            } else {
                node::Column::DeletedAt.is_null()
            };
            candidates.extend(
                node::Entity::find()
                    .secure()
                    .scope_with(scope)
                    .filter(
                        Condition::all()
                            .add(node::Column::GtsNodeTypeId.among(types.managed_nodes.clone()))
                            .add(member())
                            .add(state),
                    )
                    .project_all(tx, |query| {
                        node_ident_columns(query).into_model::<NodeIdent>()
                    })
                    .await
                    .map_err(map_scope_err)?,
            );
        }

        let stale: Vec<&NodeIdent> = candidates
            .iter()
            .filter(|row| !written.contains(&row.node_key))
            .collect();
        stale.iter().map(|row| row.id).collect()
    };

    // Edges first, and only the static ones: an analysis edge is a conclusion
    // about the content, not a copy of it.
    //
    // Two ways a static edge leaves, and the first of them is why this
    // function no longer returns early when no node is stale. An edge the
    // producer stopped declaring is gone even when both of its endpoints were
    // re-supplied -- that is what a declarative snapshot means, and reckoning
    // only through endpoints could never see it: nothing was stale, so
    // nothing was removed, and the edge stayed visible for good with no
    // replay able to repair it.
    //
    // Ownership rather than endpoint membership decides the first case. Two
    // scopes may share endpoint nodes -- different payload attributes, one
    // node satisfying both -- so "every edge between nodes of this scope"
    // would take edges another producer declared. An edge no scope has
    // claimed is left alone here and leaves only by the second route.
    //
    // One statement per way. Joined by `OR`, every edge the scope keeps is
    // also compared with the stale ids, and a generic plan does not hash
    // those: it walks the whole list for each kept edge, under the scope's
    // lock. Alone, the ids are an index condition.
    let mut removed_edges = 0;
    if !types.static_edges.is_empty() {
        let mut leaving = vec![abandoned_edges(
            &types.static_edges,
            attribute,
            value,
            declared_edges,
        )];
        if !stale_ids.is_empty() {
            leaving.push(incident_edges(&types.static_edges, &stale_ids));
        }
        for edges in leaving {
            removed_edges += edge::Entity::delete_many()
                .filter(edges)
                .secure()
                .scope_with(scope)
                .exec(tx)
                .await
                .map_err(map_scope_err)?
                .rows_affected;
        }
    }

    if stale_ids.is_empty() {
        return Ok((0, removed_edges));
    }

    // A tombstoned edge is a deleted conclusion, and it must not keep a node
    // alive on behalf of one. Left in place it does exactly that: the row is
    // still there, so the endpoint foreign key still refuses to let the node
    // go, and no later replacement can ever clean it up — the scope stops
    // converging, quietly and permanently.
    //
    // So the tombstoned edges of a departing node are purged with it. That is
    // narrower than it sounds: only edges incident to a node this replacement
    // has already decided to remove, and only ones somebody deleted earlier.
    // A *live* analysis edge still keeps its endpoint, which is the rule this
    // whole predicate exists to enforce. (Adding `deleted_at IS NULL` to the
    // reference query instead — the obvious reading — would leave the row
    // behind and have the foreign key refuse the delete, turning a silent
    // leak into a failed transaction.)
    //
    // Counted with the static edges: a row left the store, so the replacement
    // changed stored state and the revision moves, even when this is all it
    // removed.
    removed_edges += edge::Entity::delete_many()
        .filter(
            Condition::all()
                .add(edge::Column::DeletedAt.is_not_null())
                .add(
                    Condition::any()
                        .add(edge::Column::SrcNodeId.among(stale_ids.clone()))
                        .add(edge::Column::DstNodeId.among(stale_ids.clone())),
                ),
        )
        .secure()
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_err)?
        .rows_affected;

    // Then the nodes that nothing references any more. A node still carrying
    // an analysis edge stays: removing it would destroy the provenance the
    // edge holds, and the `ON DELETE RESTRICT` foreign key would refuse it in
    // any case — this predicate is what turns that refusal into a decision.
    let still_referenced: BTreeSet<i64> = edge::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::any()
                .add(edge::Column::SrcNodeId.among(stale_ids.clone()))
                .add(edge::Column::DstNodeId.among(stale_ids.clone())),
        )
        .project_all(tx, |query| {
            endpoint_pair_columns(query).into_model::<EndpointPair>()
        })
        .await
        .map_err(map_scope_err)?
        .into_iter()
        .flat_map(|row| [row.src_node_id, row.dst_node_id])
        .collect();

    let removable: Vec<i64> = stale_ids
        .into_iter()
        .filter(|id| !still_referenced.contains(id))
        .collect();
    let removed_nodes = if removable.is_empty() {
        0
    } else {
        // Membership is checked again here, in the statement, and not only in
        // the read that chose these rows. An ordinary ingest can move a node
        // out of the scope between that read and this delete -- ordinary
        // ingests do not take the scope's lock, and the secure ORM offers no
        // row lock to take -- and deleting by id alone then removed a node the
        // ingest had just reported writing, an outcome neither serial order
        // produces: ingest-then-replace never sees it as a member, and
        // replace-then-ingest deletes it and the ingest writes it back. With
        // the predicate in the statement, PostgreSQL re-evaluates it on the
        // row as the ingest left it, after waiting for its lock, and a node
        // that has left the scope stays.
        //
        // Its static edges were removed above, before this, because the
        // foreign key needs them gone first. A node that survives here without
        // them is the replace-then-ingest outcome exactly -- the replacement
        // takes the node and its edges, the ingest writes back the node alone
        // -- so the pair still lands in a state a serial order reaches.
        node::Entity::delete_many()
            .filter(
                Condition::all()
                    .add(node::Column::Id.among(removable))
                    .add(member()),
            )
            .secure()
            .scope_with(scope)
            .exec(tx)
            .await
            .map_err(map_scope_err)?
            .rows_affected
    };

    Ok((removed_nodes, removed_edges))
}

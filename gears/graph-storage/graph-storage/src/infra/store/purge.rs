//! Purge: a node and every edge incident to it removed for good
//! (gears-rust #5194).
//!
//! A soft delete keeps the row -- payload, search text and vector included --
//! and the key with it; scope replacement removes rows, but only what a
//! producer stops declaring. Purge is the one call that removes a single
//! node's data on request, which an erasure obligation needs. It takes a live
//! node or a tombstoned one, so the tombstones soft deletes left behind can be
//! erased afterwards.
//!
//! Every incident edge goes first -- static, analysis, live or tombstoned --
//! because the endpoint foreign keys are `ON DELETE RESTRICT` and because an
//! erasure outranks a conclusion drawn about what it erases. Then the node.
//! An edge another batch attaches between the two statements makes the node
//! delete fail on the foreign key, which is a conflict the caller retries,
//! never a node removed from under a live edge.

use graph_storage_sdk::models::{
    GraphRevision, NodeKey, PurgeOptions, PurgeOutcome, PurgeScopeOutcome,
};
use graph_storage_sdk::plugin_api::{GraphStoreError, StoreCtx};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use toolkit_db::legacy::DbExt;
use toolkit_db::secure::{DBRunner, SecureDeleteExt, SecureEntityExt};

use crate::infra::projections::{NodeIdent, PurgeTarget, node_ident_columns, purge_target_columns};
use crate::infra::storage::entity::{edge, node};
use crate::infra::storage::members::Members as _;
use crate::infra::store::ingest::{bump_revision, current_revision, source_epoch};
use crate::infra::store::{PgGraphStore, TxStoreError, map_scope_err};

pub async fn purge_node(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    key: NodeKey,
    options: PurgeOptions,
) -> Result<PurgeOutcome, GraphStoreError> {
    let tenant = ctx.tenant;
    let scope = ctx.scope.clone();
    store
        .db()
        .transaction_ref_mapped::<_, PurgeOutcome, TxStoreError>(move |tx| {
            let key = key.clone();
            let scope = scope.clone();
            Box::pin(async move {
                // A purge of a fenced tenant's node is refused like any other
                // write: its revision bump would recreate a row the
                // offboarding already removed.
                let outcome = super::offboarding::fenced_write(
                    tenant,
                    &scope,
                    tx,
                    |outcome: &PurgeOutcome| {
                        // A purge that removed anything bumped the revision.
                        if outcome.purged_nodes + outcome.purged_edges > 0 {
                            super::offboarding::Wrote::Revision
                        } else {
                            super::offboarding::Wrote::Nothing
                        }
                    },
                    Box::pin(purge_in_tx(tenant, &scope, tx, &key, options)),
                )
                .await?;
                Ok(outcome)
            })
        })
        .await
        .map_err(|TxStoreError(error)| error)
}

/// The purge itself, in the caller's transaction.
async fn purge_in_tx(
    tenant: uuid::Uuid,
    scope: &toolkit_security::AccessScope,
    tx: &impl DBRunner,
    key: &NodeKey,
    options: PurgeOptions,
) -> Result<PurgeOutcome, GraphStoreError> {
    let epoch = source_epoch(scope, tx).await?;
    // Live or tombstoned: both hold the key and the data.
    let stored = node::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(Condition::all().add(node::Column::NodeKey.eq(key.clone())))
        .limit(1)
        .project_all(tx, |query| {
            purge_target_columns(query).into_model::<PurgeTarget>()
        })
        .await
        .map_err(map_scope_err)?
        .into_iter()
        .next();
    let Some(stored) = stored else {
        return Ok(PurgeOutcome {
            revision: GraphRevision {
                source_epoch: epoch,
                revision: current_revision(scope, tx).await?,
            },
            purged_nodes: 0,
            purged_edges: 0,
        });
    };

    if let Some(expected) = options.expected_created_at
        && stored.created_at != expected
    {
        return Err(another_instance(key, expected, stored.created_at));
    }
    if options.only_tombstoned && stored.deleted_at.is_none() {
        return Err(GraphStoreError::Conflict {
            reason: format!(
                "node `{key}` is live and the purge asked for a tombstoned one \
                 only; soft-delete it first, or purge without only_tombstoned"
            ),
        });
    }

    // The node was found under the caller's whole scope; its edges
    // are deleted in the node's own tenant. The caller's scope
    // cannot serve: it can name resources by id, and `id` is each
    // entity's own column, so the node's id applied to `edge.id`
    // keeps its incident edges; and a scope with no tenant
    // constraint at all has no tenant part to narrow to. Either
    // way the edges stay and the foreign key refuses the node.
    // Erasing a node erases its edges in its tenant, whoever
    // declared them.
    let purged_edges = edge::Entity::delete_many()
        .filter(
            Condition::any()
                .add(edge::Column::SrcNodeId.eq(stored.id))
                .add(edge::Column::DstNodeId.eq(stored.id)),
        )
        .secure()
        .scope_with(&toolkit_security::AccessScope::for_tenant(stored.tenant_id))
        .exec(tx)
        .await
        .map_err(map_scope_err)?
        .rows_affected;
    let purged_nodes = node::Entity::delete_many()
        .filter(Condition::all().add(node::Column::Id.eq(stored.id)))
        .secure()
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_err)?
        .rows_affected;

    let revision = if purged_nodes + purged_edges > 0 {
        bump_revision(tenant, scope, tx).await?
    } else {
        current_revision(scope, tx).await?
    };
    Ok(PurgeOutcome {
        revision: GraphRevision {
            source_epoch: epoch,
            revision,
        },
        purged_nodes,
        purged_edges,
    })
}

/// The refusal of a purge bound by `expected_created_at` to a node that is
/// not the one stored under the key now. Shared with the in-memory store.
pub(crate) fn another_instance(
    key: &str,
    expected: time::OffsetDateTime,
    stored: time::OffsetDateTime,
) -> GraphStoreError {
    GraphStoreError::Conflict {
        reason: format!(
            "the node under key `{key}` was created at {stored}, not at {expected}: it is \
             another node than the one this purge names, and it is left alone"
        ),
    }
}

/// One batch of a scope purge, in its own transaction, fenced like every
/// write: up to `max_nodes` members of the scope `attribute = value` in the
/// caller's tenant, live or tombstoned, and every edge incident to them.
pub async fn purge_scope_batch(
    store: &PgGraphStore,
    ctx: &StoreCtx<'_>,
    attribute: &str,
    value: &serde_json::Value,
    max_nodes: u32,
) -> Result<PurgeScopeOutcome, GraphStoreError> {
    if !super::scope::plain(attribute) {
        return Err(GraphStoreError::InvalidQuery {
            what: format!(
                "scope attribute `{attribute}` is not a plain payload field name \
                 (`[A-Za-z0-9_.-]`, at most 128 characters)"
            ),
        });
    }
    let tenant = ctx.tenant;
    let scope = ctx.scope.clone();
    let (attribute, value) = (attribute.to_owned(), value.clone());
    store
        .db()
        .transaction_ref_mapped::<_, PurgeScopeOutcome, TxStoreError>(move |tx| {
            let scope = scope.clone();
            let (attribute, value) = (attribute.clone(), value.clone());
            Box::pin(async move {
                let outcome = super::offboarding::fenced_write(
                    tenant,
                    &scope,
                    tx,
                    |outcome: &PurgeScopeOutcome| {
                        if outcome.purged_nodes + outcome.purged_edges > 0 {
                            super::offboarding::Wrote::Revision
                        } else {
                            super::offboarding::Wrote::Nothing
                        }
                    },
                    Box::pin(purge_scope_in_tx(
                        tenant, &scope, tx, &attribute, &value, max_nodes,
                    )),
                )
                .await?;
                Ok(outcome)
            })
        })
        .await
        .map_err(|TxStoreError(error)| error)
}

/// The batch itself, in the caller's transaction.
///
/// Members are read live first and then tombstoned, in two statements,
/// because the indexes that serve membership are partial on `deleted_at`
/// (as `scope::remove_stale` reads them). They are then locked, in key order
/// as an ingest locks its rows, and asked for membership again: a node an
/// ingest moved out of the scope after the read stays, and so do its edges,
/// and no edge can be attached to a locked one. Then the edges go -- the
/// endpoint foreign keys are `ON DELETE RESTRICT` -- in the tenant, whoever
/// declared them, and the nodes.
async fn purge_scope_in_tx(
    tenant: uuid::Uuid,
    scope: &toolkit_security::AccessScope,
    tx: &impl DBRunner,
    attribute: &str,
    value: &serde_json::Value,
    max_nodes: u32,
) -> Result<PurgeScopeOutcome, GraphStoreError> {
    let epoch = source_epoch(scope, tx).await?;
    let cap = u64::from(max_nodes);
    let mut ids: Vec<i64> = Vec::new();
    for tombstoned in [false, true] {
        let left = cap.saturating_sub(ids.len() as u64);
        if left == 0 {
            break;
        }
        let state = if tombstoned {
            node::Column::DeletedAt.is_not_null()
        } else {
            node::Column::DeletedAt.is_null()
        };
        ids.extend(
            node::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(
                    Condition::all()
                        .add(node::Column::TenantId.eq(tenant))
                        .add(super::scope::membership(attribute, value.clone()))
                        .add(state),
                )
                .limit(left)
                .project_all(tx, |query| {
                    node_ident_columns(query).into_model::<NodeIdent>()
                })
                .await
                .map_err(map_scope_err)?
                .into_iter()
                .map(|row| row.id),
        );
    }
    let complete = (ids.len() as u64) < cap;
    let ids = lock_members(scope, tx, ids, attribute, value).await?;
    if ids.is_empty() {
        return Ok(PurgeScopeOutcome {
            revision: GraphRevision {
                source_epoch: epoch,
                revision: current_revision(scope, tx).await?,
            },
            purged_nodes: 0,
            purged_edges: 0,
            complete,
        });
    }

    let purged_edges = edge::Entity::delete_many()
        .filter(
            Condition::any()
                .add(edge::Column::SrcNodeId.among(ids.clone()))
                .add(edge::Column::DstNodeId.among(ids.clone())),
        )
        .secure()
        .scope_with(&toolkit_security::AccessScope::for_tenant(tenant))
        .exec(tx)
        .await
        .map_err(map_scope_err)?
        .rows_affected;
    let purged_nodes = node::Entity::delete_many()
        .filter(Condition::all().add(node::Column::Id.among(ids)))
        .secure()
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_err)?
        .rows_affected;

    let revision = if purged_nodes + purged_edges > 0 {
        bump_revision(tenant, scope, tx).await?
    } else {
        current_revision(scope, tx).await?
    };
    Ok(PurgeScopeOutcome {
        revision: GraphRevision {
            source_epoch: epoch,
            revision,
        },
        purged_nodes,
        purged_edges,
        complete,
    })
}

/// Those of `ids` that are still members of the scope, locked `FOR UPDATE`
/// until the transaction ends.
async fn lock_members(
    scope: &toolkit_security::AccessScope,
    tx: &impl DBRunner,
    ids: Vec<i64>,
    attribute: &str,
    value: &serde_json::Value,
) -> Result<Vec<i64>, GraphStoreError> {
    if ids.is_empty() {
        return Ok(ids);
    }
    let rows: Vec<NodeIdent> = node::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::all()
                .add(node::Column::Id.among(ids))
                .add(super::scope::membership(attribute, value.clone())),
        )
        .project_all(tx, |query| {
            node_ident_columns(query)
                .order_by_asc(node::Column::NodeKey)
                .lock(sea_orm::sea_query::LockType::Update)
                .into_model::<NodeIdent>()
        })
        .await
        .map_err(map_scope_err)?;
    Ok(rows.into_iter().map(|row| row.id).collect())
}

//! Narrow column lists for the lookups that want one or two fields.
//!
//! A `gts_type` row carries a whole JSON schema and its resolved traits; a
//! `node` row carries a payload, a search text and a 384-lane embedding. Most
//! of the reads in this gear want an identifier, a key or a pair of endpoint
//! ids, and `Entity::find(..).all(..)` brings the rest back to be dropped on
//! the next line — on hot paths, at a cost that scales with how wide the
//! tenant's data happens to be rather than with the work being done.
//!
//! They live together for the reason the canonical JSON rendering does: the
//! first two of these were written separately, and the third was about to be
//! a third copy. One home also means one place for the rendered-SQL tests
//! that keep them narrow, since widening a projection compiles, runs and
//! answers correctly — the regression is invisible without a test that reads
//! the statement.

use sea_orm::sea_query::Expr;
use sea_orm::{EntityTrait, ExprTrait as _, QuerySelect, Select};

use crate::infra::storage::entity::{edge, gts_type, node};

/// What a purge needs of the node it removes: its id, the tenant its edges
/// are deleted in, and whether it is already tombstoned.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct PurgeTarget {
    pub id: i64,
    pub tenant_id: uuid::Uuid,
    pub created_at: time::OffsetDateTime,
    pub deleted_at: Option<time::OffsetDateTime>,
}

pub fn purge_target_columns(query: Select<node::Entity>) -> Select<node::Entity> {
    query
        .select_only()
        .column(node::Column::Id)
        .column(node::Column::TenantId)
        .column(node::Column::CreatedAt)
        .column(node::Column::DeletedAt)
}

/// A node's identity: the key a producer addresses it by, and the id
/// everything internal joins on.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct NodeIdent {
    pub id: i64,
    pub node_key: String,
}

pub fn node_ident_columns(query: Select<node::Entity>) -> Select<node::Entity> {
    query
        .select_only()
        .column(node::Column::Id)
        .column(node::Column::NodeKey)
}

/// A node's identity and its type: what an adjacency entry says about the
/// node at the far end of an edge.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct NodeTyped {
    pub id: i64,
    pub node_key: String,
    pub gts_node_type_id: i32,
}

pub fn node_typed_columns(query: Select<node::Entity>) -> Select<node::Entity> {
    query
        .select_only()
        .column(node::Column::Id)
        .column(node::Column::NodeKey)
        .column(node::Column::GtsNodeTypeId)
}

/// A registered type's interned id, when the name it was looked up by is
/// already in hand.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct TypeId {
    pub id: i32,
}

pub fn type_id_columns(query: Select<gts_type::Entity>) -> Select<gts_type::Entity> {
    query.select_only().column(gts_type::Column::Id)
}

/// Both halves of the interned-type map, for answers that name types.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct TypeName {
    pub id: i32,
    pub gts_type_id: String,
}

pub fn type_name_columns(query: Select<gts_type::Entity>) -> Select<gts_type::Entity> {
    query
        .select_only()
        .column(gts_type::Column::Id)
        .column(gts_type::Column::GtsTypeId)
}

/// A type's interned id, its name and its resolved traits, without the schema.
///
/// The projection read needs the traits to decide which payload paths a
/// `$filter` may name, and the id to narrow the statement; the schema the
/// type was registered with is the widest column on the row and plays no
/// part in either.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct TypeTraits {
    pub id: i32,
    pub gts_type_id: String,
    pub effective_traits: serde_json::Value,
}

pub fn type_traits_columns(query: Select<gts_type::Entity>) -> Select<gts_type::Entity> {
    query
        .select_only()
        .column(gts_type::Column::Id)
        .column(gts_type::Column::GtsTypeId)
        .column(gts_type::Column::EffectiveTraits)
}

/// An edge's storage id alone: what the edge listing orders and merges its
/// two sides on before it reads any payload.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EdgeId {
    pub id: i64,
}

pub fn edge_id_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query.select_only().column(edge::Column::Id)
}

/// An edge's key and payload: what a traversal that asked for edge payloads
/// adds to the references the walk already built.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EdgePayload {
    pub edge_key: String,
    pub payload: serde_json::Value,
}

pub fn edge_payload_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::EdgeKey)
        .column(edge::Column::Payload)
}

/// A listed edge's storage id and payload.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct ListedEdgePayload {
    pub id: i64,
    pub payload: serde_json::Value,
}

pub fn listed_edge_payload_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::Id)
        .column(edge::Column::Payload)
}

/// An edge's own id, the two nodes it holds and whether it is tombstoned:
/// what a delete needs to tombstone it and to check its endpoints are
/// visible, in one read, so a revive that commits after the read cannot
/// change the answer halfway.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EdgeEnds {
    pub id: i64,
    pub src_node_id: i64,
    pub dst_node_id: i64,
    pub version: i64,
    pub deleted_at: Option<time::OffsetDateTime>,
}

pub fn edge_ends_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::Id)
        .column(edge::Column::SrcNodeId)
        .column(edge::Column::DstNodeId)
        .column(edge::Column::Version)
        .column(edge::Column::DeletedAt)
}

/// The scope that owns an edge, for a write that matched nothing to say
/// whether the row was claimed or removed.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EdgeOwner {
    pub scope_attribute: Option<String>,
    pub scope_value: Option<String>,
}

pub fn edge_owner_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::ScopeAttribute)
        .column(edge::Column::ScopeValue)
}

/// Whether a node is tombstoned: what a conflict re-read asks, to say which
/// of its causes the caller hit.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct NodeState {
    pub deleted_at: Option<time::OffsetDateTime>,
}

pub fn node_state_columns(query: Select<node::Entity>) -> Select<node::Entity> {
    query.select_only().column(node::Column::DeletedAt)
}

/// Which row holds an edge key and whether it is tombstoned: what a delete
/// that lost its compare-and-set asks, to tell a row already deleted, or
/// deleted and revived, from a key now held by another row; and the ids a
/// node delete tombstones its incident edges by.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EdgeState {
    pub id: i64,
    pub deleted_at: Option<time::OffsetDateTime>,
}

pub fn edge_state_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::Id)
        .column(edge::Column::DeletedAt)
}

/// A registered type without its schema.
///
/// The schema is the one wide column on `gts_type`, and every read that is
/// not about the schema itself -- matching type patterns, resolving a
/// family, deciding which types a scope manages, validating an endpoint --
/// wants the identifiers and the resolved traits and nothing else. Only the
/// reads that answer with a schema, or walk one, read it.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct TypeMeta {
    pub id: i32,
    pub gts_type_uuid: uuid::Uuid,
    pub gts_type_id: String,
    pub kind: String,
    pub effective_traits: serde_json::Value,
}

pub fn type_meta_columns(query: Select<gts_type::Entity>) -> Select<gts_type::Entity> {
    query
        .select_only()
        .column(gts_type::Column::Id)
        .column(gts_type::Column::GtsTypeUuid)
        .column(gts_type::Column::GtsTypeId)
        .column(gts_type::Column::Kind)
        .column(gts_type::Column::EffectiveTraits)
}

/// Which two nodes an edge holds — all a reference check asks.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EndpointPair {
    pub src_node_id: i64,
    pub dst_node_id: i64,
}

pub fn endpoint_pair_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::SrcNodeId)
        .column(edge::Column::DstNodeId)
}

/// What one hop needs of an edge: which edge, of which type, between which
/// two nodes, and which of several same-typed relations it is (the
/// discriminator). Read per hop for every live incident edge, so its payload
/// and audit columns were the widest thing on the traversal hot path.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct EdgeHop {
    pub edge_key: String,
    pub gts_edge_type_id: i32,
    pub src_node_id: i64,
    pub dst_node_id: i64,
    pub discriminator: Option<String>,
}

pub fn edge_hop_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    query
        .select_only()
        .column(edge::Column::EdgeKey)
        .column(edge::Column::GtsEdgeTypeId)
        .column(edge::Column::SrcNodeId)
        .column(edge::Column::DstNodeId)
        .column(edge::Column::Discriminator)
}

/// An edge as a listing of references returns it: what a hop needs, and the
/// storage id the next page starts after.
#[derive(Debug, sea_orm::FromQueryResult)]
pub struct ListedEdge {
    pub id: i64,
    pub edge_key: String,
    pub gts_edge_type_id: i32,
    pub src_node_id: i64,
    pub dst_node_id: i64,
    pub discriminator: Option<String>,
}

pub fn listed_edge_columns(query: Select<edge::Entity>) -> Select<edge::Entity> {
    edge_hop_columns(query).column(edge::Column::Id)
}

/// The node select a listing starts from: every column `NodeRow` and the
/// listing's cursor read, and not the two wide ones.
///
/// `embedding` (a 384-lane vector, ~1.5 KiB) and `search_text` are returned
/// by no listing, and reading them for every row of every page was most of a
/// page's bytes on the wire (gears-rust #5043). They are selected as a typed
/// `NULL` and an empty string instead, so the row still decodes as a
/// `node::Model` -- the platform pager needs the entity's model, and the
/// listing's cursor and envelope are built from it -- while the values a
/// listing never looks at are not read from the table.
///
/// `payload` is the third wide column, and the widest a caller controls. A
/// listing that returns it, or builds its cursor from it, reads it; any other
/// selects a JSON `null` in its place, for the same reason.
pub fn node_listing_select(with_payload: bool) -> Select<node::Entity> {
    use sea_orm::Iterable as _;
    if with_payload {
        return narrow_node_columns(node::Entity::find());
    }
    node::Entity::find()
        .select_only()
        .columns(node::Column::iter().filter(|c| {
            !matches!(
                c,
                node::Column::Embedding | node::Column::SearchText | node::Column::Payload
            )
        }))
        .column_as(Expr::cust("NULL::vector"), "embedding")
        .column_as(Expr::val(""), "search_text")
        .column_as(Expr::cust("'null'::jsonb"), "payload")
}

/// Every `node` column but the two wide ones, which are selected as a typed
/// `NULL` and an empty string so the row still decodes as a `node::Model`.
fn narrow_node_columns(query: Select<node::Entity>) -> Select<node::Entity> {
    use sea_orm::Iterable as _;
    query
        .select_only()
        .columns(
            node::Column::iter()
                .filter(|c| !matches!(c, node::Column::Embedding | node::Column::SearchText)),
        )
        .column_as(Expr::cust("NULL::vector"), "embedding")
        .column_as(Expr::val(""), "search_text")
}

/// A node as the view reads (`get_node`, hydration) decode it: the narrow
/// model plus whether a vector is stored.
///
/// A `NodeView` says only `has_embedding` about the vector and nothing about
/// the search text, so neither is read from the table: the model's two wide
/// fields are the placeholders of [`narrow_node_columns`], and the flag is the
/// database's answer to `embedding IS NOT NULL`. Hydrating a neighbourhood of
/// 1 000 nodes no longer carries 1 000 vectors over the wire to test each for
/// presence.
#[derive(Debug)]
pub struct NodeViewRow {
    pub model: node::Model,
    pub has_embedding: bool,
}

impl sea_orm::FromQueryResult for NodeViewRow {
    fn from_query_result(res: &sea_orm::QueryResult, pre: &str) -> Result<Self, sea_orm::DbErr> {
        Ok(Self {
            model: node::Model::from_query_result(res, pre)?,
            has_embedding: res.try_get(pre, "has_embedding")?,
        })
    }
}

pub fn node_view_columns(query: Select<node::Entity>) -> Select<node::Entity> {
    narrow_node_columns(query).column_as(
        Expr::col((node::Entity, node::Column::Embedding)).is_not_null(),
        "has_embedding",
    )
}

#[cfg(test)]
mod tests {
    use sea_orm::{DatabaseBackend, EntityTrait, QueryTrait};

    use super::{
        edge, edge_ends_columns, edge_hop_columns, edge_owner_columns, edge_state_columns,
        endpoint_pair_columns, gts_type, node, node_ident_columns, node_listing_select,
        node_state_columns, node_typed_columns, node_view_columns, type_id_columns,
        type_meta_columns, type_name_columns, type_traits_columns,
    };

    /// The columns no projection here may read, by entity. Each of them is
    /// the reason the projection exists.
    const WIDE_NODE: [&str; 3] = ["payload", "search_text", "embedding"];
    const WIDE_TYPE: [&str; 2] = ["schema", "traits"];
    const WIDE_EDGE: [&str; 1] = ["payload"];

    fn rendered<E: EntityTrait>(query: &sea_orm::Select<E>) -> String {
        query.build(DatabaseBackend::Postgres).to_string()
    }

    fn holds(sql: &str, forbidden: &[&str], needed: &[&str]) {
        for wide in forbidden {
            assert!(!sql.contains(wide), "must not read `{wide}`: {sql}");
        }
        for want in needed {
            assert!(sql.contains(want), "needs `{want}`: {sql}");
        }
    }

    #[test]
    fn a_node_identity_reads_two_columns() {
        holds(
            &rendered(&node_ident_columns(node::Entity::find())),
            &WIDE_NODE,
            &["id", "node_key"],
        );
    }

    #[test]
    fn an_interned_type_id_reads_one_column() {
        let sql = rendered(&type_id_columns(gts_type::Entity::find()));
        holds(&sql, &WIDE_TYPE, &["id"]);
        assert!(
            !sql.contains("gts_type_id"),
            "the id alone is what this one is for: {sql}"
        );
    }

    #[test]
    fn a_type_name_map_reads_two_columns() {
        holds(
            &rendered(&type_name_columns(gts_type::Entity::find())),
            &WIDE_TYPE,
            &["id", "gts_type_id"],
        );
    }

    #[test]
    fn an_endpoint_pair_reads_two_columns() {
        holds(
            &rendered(&endpoint_pair_columns(edge::Entity::find())),
            &WIDE_EDGE,
            &["src_node_id", "dst_node_id"],
        );
    }

    #[test]
    fn an_edge_hop_reads_five_columns() {
        holds(
            &rendered(&edge_hop_columns(edge::Entity::find())),
            &WIDE_EDGE,
            &[
                "edge_key",
                "gts_edge_type_id",
                "src_node_id",
                "dst_node_id",
                "discriminator",
            ],
        );
    }

    #[test]
    fn a_listing_reads_neither_the_vector_nor_the_search_text() {
        let sql = rendered(&node_listing_select(true));
        for wide in ["\"node\".\"embedding\"", "\"node\".\"search_text\""] {
            assert!(!sql.contains(wide), "must not read {wide}: {sql}");
        }
        for want in ["node_key", "payload", "version", "updated_at"] {
            assert!(sql.contains(want), "needs `{want}`: {sql}");
        }
    }

    #[test]
    fn a_listing_without_payloads_leaves_the_payload_unread() {
        let sql = rendered(&node_listing_select(false));
        for wide in [
            "\"node\".\"payload\"",
            "\"node\".\"embedding\"",
            "\"node\".\"search_text\"",
        ] {
            assert!(!sql.contains(wide), "must not read {wide}: {sql}");
        }
        for want in ["node_key", "version", "updated_at"] {
            assert!(sql.contains(want), "needs `{want}`: {sql}");
        }
    }

    #[test]
    fn a_view_read_tests_the_vector_for_presence_and_reads_no_search_text() {
        let sql = rendered(&node_view_columns(node::Entity::find()));
        assert!(
            !sql.contains("\"node\".\"search_text\""),
            "must not read the search text: {sql}"
        );
        assert_eq!(
            sql.matches("\"node\".\"embedding\"").count(),
            1,
            "the vector is named once, inside the presence test: {sql}"
        );
        assert!(
            sql.contains("\"node\".\"embedding\" IS NOT NULL AS \"has_embedding\""),
            "the presence is computed by the database: {sql}"
        );
        for want in [
            "node_key",
            "payload",
            "version",
            "updated_at",
            "deleted_by_subject_id",
        ] {
            assert!(sql.contains(want), "needs `{want}`: {sql}");
        }
    }

    #[test]
    fn a_types_traits_are_read_without_its_schema() {
        let sql = rendered(&type_traits_columns(gts_type::Entity::find()));
        holds(&sql, &["schema"], &["id", "effective_traits"]);
    }

    #[test]
    fn a_neighbour_reads_its_identity_and_type_and_no_more() {
        holds(
            &rendered(&node_typed_columns(node::Entity::find())),
            &WIDE_NODE,
            &["id", "node_key", "gts_node_type_id"],
        );
    }

    #[test]
    fn an_edges_ends_read_four_columns() {
        holds(
            &rendered(&edge_ends_columns(edge::Entity::find())),
            &WIDE_EDGE,
            &["id", "src_node_id", "dst_node_id", "deleted_at"],
        );
    }

    #[test]
    fn an_edges_state_reads_two_columns() {
        holds(
            &rendered(&edge_state_columns(edge::Entity::find())),
            &WIDE_EDGE,
            &["id", "deleted_at"],
        );
    }

    /// The lost-write re-read wants the owner and nothing else.
    #[test]
    fn an_edges_owner_reads_two_columns() {
        holds(
            &rendered(&edge_owner_columns(edge::Entity::find())),
            &WIDE_EDGE,
            &["scope_attribute", "scope_value"],
        );
    }

    #[test]
    fn a_nodes_state_reads_one_column() {
        holds(
            &rendered(&node_state_columns(node::Entity::find())),
            &WIDE_NODE,
            &["deleted_at"],
        );
    }

    #[test]
    fn a_types_meta_reads_everything_but_its_schema() {
        holds(
            &rendered(&type_meta_columns(gts_type::Entity::find())),
            &["type_schema"],
            &[
                "id",
                "gts_type_uuid",
                "gts_type_id",
                "kind",
                "effective_traits",
            ],
        );
    }
}

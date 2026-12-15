//! Permission labels and reason identities. These schemas grant no authority.
pub mod permissions;
use bss_orders_sdk::catalog::{OPERATIONS, Reason};
pub use permissions::{ORDER, PERMISSIONS, Permission};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use toolkit_gts::gts_id;
use types_registry_sdk::GtsId;

/// The only JSON Schema dialect the managed registry admits.
const DRAFT_07: &str = "http://json-schema.org/draft-07/schema#";

fn entities() -> Vec<Value> {
    let mut schemas: BTreeSet<&str> = PERMISSIONS.iter().map(|p| p.resource).collect();
    schemas.insert(gts_id!("cf.bss.orders.err.v1~"));
    schemas.extend(Reason::ALL.iter().map(|r| r.mapping().gts_id));
    let mut values: Vec<Value> = schemas
        .into_iter()
        .map(|id| {
            json!({
                "$id": format!("gts://{id}"), "$schema": DRAFT_07,
                "type": "object", "title": id,
            })
        })
        .collect();
    values.push(json!({
        "$id": format!("gts://{}", gts_id!("cf.bss.orders.category.v1~")),
        "$schema": DRAFT_07,
        "type": "object", "required": ["id"],
        "properties": {"id": {"type": "string"}},
    }));
    // Registration is not admission: change stays refused by capture in this phase.
    for id in [
        gts_id!("cf.bss.orders.category.v1~cf.bss.orders.new_sale.v1"),
        gts_id!("cf.bss.orders.category.v1~cf.bss.orders.change.v1"),
    ] {
        values.push(json!({"id": id}));
    }
    values.extend(PERMISSIONS.iter().map(|p| {
        json!({
            "id": p.id, "resource_type": p.resource, "action": p.action,
            "display_name": format!("Orders {}", p.action),
        })
    }));
    values
}

/// The resource, error, reason and category types and the category and permission instances,
/// keyed by GTS id: the config-free part of the `bss-orders` publication that the runtime admits
/// before `init`. The event contract is not among them: it is declared to the crate's collector
/// (`crate::infra::events::schema`).
///
/// # Errors
/// An entity without a valid GTS id.
pub fn publication_entities() -> anyhow::Result<Vec<(GtsId, Value)>> {
    entities()
        .into_iter()
        .map(|entity| {
            let id = entity
                .get("$id")
                .or_else(|| entity.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("Orders entity without an id: {entity}"))?;
            let id = GtsId::try_new(id.trim_start_matches("gts://"))
                .map_err(|e| anyhow::anyhow!("Orders entity id {id}: {e}"))?;
            Ok((id, entity))
        })
        .collect()
}

/// Validate static operation/reason/permission declarations before publishing the SDK provider.
///
/// # Errors
/// Returns an error on duplicate identifiers or an unregistered operation action.
pub fn validate_catalog() -> anyhow::Result<()> {
    let ids: BTreeSet<_> = OPERATIONS.iter().map(|o| o.id).collect();
    anyhow::ensure!(ids.len() == OPERATIONS.len(), "duplicate Orders operation");
    // Every operation has exactly one REST binding, and no two share a method and path (D-219).
    let routes = &crate::api::rest::wire::ROUTES;
    anyhow::ensure!(
        routes.len() == OPERATIONS.len()
            && OPERATIONS
                .iter()
                .zip(routes.iter())
                .all(|(o, r)| o.id == r.id),
        "Orders REST bindings drifted from the operation catalog"
    );
    let bindings: BTreeSet<_> = routes.iter().map(|r| (r.method, r.path)).collect();
    anyhow::ensure!(bindings.len() == routes.len(), "duplicate Orders operation");
    let reasons: BTreeSet<_> = Reason::ALL.iter().map(|r| r.mapping().code).collect();
    anyhow::ensure!(
        reasons.len() == Reason::ALL.len(),
        "duplicate Orders reason"
    );
    let permissions: BTreeSet<_> = PERMISSIONS
        .iter()
        .map(|p| (p.logical_resource, p.logical_action))
        .collect();
    anyhow::ensure!(
        permissions.len() == PERMISSIONS.len(),
        "duplicate Orders permission"
    );
    for op in OPERATIONS {
        for action in crate::authz::logical_actions(op) {
            let action = action.map_err(|e| anyhow::anyhow!("Orders operation {} {e}", op.id))?;
            let (resource, logical) = action.logical();
            anyhow::ensure!(
                permissions.contains(&(resource, logical)),
                "Orders operation {} has no {resource}.{logical} permission",
                op.id
            );
        }
    }
    anyhow::ensure!(
        crate::infra::storage::TABLE_PREFIX == "bss_orders__",
        "Orders table namespace mismatch"
    );
    Ok(())
}

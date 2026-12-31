//! In-memory snapshot of `(tenants, tenant_closure)` consumed by the
//! pure-Rust integrity classifiers.
//!
//! The shape mirrors a projection of the `SeaORM` entities
//! `crate::infra::storage::entity::{tenants, tenant_closure}`. The loader
//! (`integrity/loader.rs`) produces `Vec<TenantSnap>` +
//! `Vec<ClosureSnap>` from a `REPEATABLE READ` `SecureSelect` and hands
//! them to [`Snapshot::new`], which precomputes the indexes used by the
//! classifiers in `integrity/classifiers/`.
//!
//! Per the spec (phase-01 §4) provisioning rows MUST NOT enter the
//! snapshot — the loader filters `tenants.status` to the SDK-visible set
//! `{Active, Suspended, Deleted}`, so classifiers can assume they never
//! observe `TenantStatus::Provisioning`.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::domain::tenant::model::TenantStatus;

/// Projection of a `tenants` row used by classifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantSnap {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub status: TenantStatus,
    pub depth: i32,
    pub self_managed: bool,
    pub path: String,
}

/// Projection of a `tenant_closure` row used by classifiers.
///
/// The schema has no `depth` column on closure (see
/// `migrations/0001_create_tenants.sql`); only `tenants.depth` carries the
/// stored depth, and the depth classifier compares it to the parent-walk
/// derived depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureSnap {
    pub ancestor_id: Uuid,
    pub descendant_id: Uuid,
    pub barrier: i16,
    pub descendant_status: TenantStatus,
}

/// Owned snapshot + precomputed indexes consumed by the classifiers.
///
/// Storage scales with tenant rows, their path bytes and closure edges.
#[derive(Debug, Clone)]
pub struct Snapshot {
    tenants: Vec<TenantSnap>,
    closure: Vec<ClosureSnap>,

    tenant_by_id: HashMap<Uuid, usize>,
    closure_set: HashSet<(Uuid, Uuid)>,
}

impl Snapshot {
    /// Build the lookup indexes once for all classifiers.
    #[must_use]
    pub fn new(tenants: Vec<TenantSnap>, closure: Vec<ClosureSnap>) -> Self {
        let mut tenant_by_id: HashMap<Uuid, usize> = HashMap::with_capacity(tenants.len());
        // Index the owned rows without duplicating their variable-length paths.
        for (index, t) in tenants.iter().enumerate() {
            tenant_by_id.insert(t.id, index);
        }
        let mut closure_set: HashSet<(Uuid, Uuid)> = HashSet::with_capacity(closure.len());
        for c in &closure {
            closure_set.insert((c.ancestor_id, c.descendant_id));
        }
        Self {
            tenants,
            closure,
            tenant_by_id,
            closure_set,
        }
    }

    /// All tenant rows in the snapshot.
    #[must_use]
    pub(crate) fn tenants(&self) -> &[TenantSnap] {
        &self.tenants
    }

    /// All closure rows in the snapshot.
    #[must_use]
    pub(crate) fn closure(&self) -> &[ClosureSnap] {
        &self.closure
    }

    /// Derive both values from the same parent walk. A cycle or absent
    /// ancestor leaves neither value well-defined, even for a descendant
    /// that is itself outside the cycle.
    pub(super) fn derived_position(&self, id: Uuid) -> Option<(usize, String)> {
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        let mut cursor = Some(id);
        while let Some(current) = cursor {
            if !seen.insert(current) {
                return None;
            }
            chain.push(current);
            cursor = self.tenant(current)?.parent_id;
        }

        let mut path = String::with_capacity(chain.len() * (1 + uuid::fmt::Hyphenated::LENGTH));
        for segment in chain.iter().rev() {
            path.push('/');
            path.push_str(
                segment
                    .hyphenated()
                    .encode_lower(&mut Uuid::encode_buffer()),
            );
        }
        Some((chain.len() - 1, path))
    }

    /// Lookup a tenant by id.
    #[must_use]
    pub(crate) fn tenant(&self, id: Uuid) -> Option<&TenantSnap> {
        self.tenant_by_id.get(&id).map(|&i| &self.tenants[i])
    }

    /// Whether any tenant with the given id is present in the snapshot.
    #[must_use]
    pub(crate) fn has_tenant(&self, id: Uuid) -> bool {
        self.tenant_by_id.contains_key(&id)
    }

    /// Whether the closure contains the `(ancestor, descendant)` pair.
    #[must_use]
    pub(crate) fn has_closure_edge(&self, ancestor: Uuid, descendant: Uuid) -> bool {
        self.closure_set.contains(&(ancestor, descendant))
    }
}

/// Build the paging key for a fixture from its explicit root-to-leaf IDs.
#[cfg(test)]
pub(super) fn test_path(ids: &[u128]) -> String {
    let mut path = String::new();
    for &id in ids {
        path.push('/');
        path.push_str(&Uuid::from_u128(id).to_string());
    }
    path
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn t(id: u128, parent: Option<u128>, depth: i32) -> TenantSnap {
        TenantSnap {
            id: Uuid::from_u128(id),
            parent_id: parent.map(Uuid::from_u128),
            status: TenantStatus::Active,
            depth,
            self_managed: false,
            path: String::new(),
        }
    }

    fn c(a: u128, d: u128) -> ClosureSnap {
        ClosureSnap {
            ancestor_id: Uuid::from_u128(a),
            descendant_id: Uuid::from_u128(d),
            barrier: 0,
            descendant_status: TenantStatus::Active,
        }
    }

    #[test]
    fn empty_snapshot_has_no_tenants_or_edges() {
        let snap = Snapshot::new(vec![], vec![]);
        assert!(snap.tenants().is_empty());
        assert!(snap.closure().is_empty());
        assert!(!snap.has_tenant(Uuid::from_u128(1)));
        assert!(!snap.has_closure_edge(Uuid::from_u128(1), Uuid::from_u128(1)));
    }

    #[test]
    fn closure_edge_with_absent_ancestor_is_queryable() {
        // Ancestor id=99 is NOT in the tenants list — this exercises the
        // mismatch the repair planner depends on (orphaned closure edges
        // whose ancestor tenant was deleted or never existed).
        let snap = Snapshot::new(vec![t(1, None, 0)], vec![c(99, 1)]);
        assert!(snap.has_closure_edge(Uuid::from_u128(99), Uuid::from_u128(1)));
        assert!(!snap.has_tenant(Uuid::from_u128(99)));
        assert!(snap.has_tenant(Uuid::from_u128(1)));
    }

    #[test]
    fn duplicate_tenant_ids_last_write_wins() {
        // Two TenantSnap entries share id=1 but differ in depth. The
        // HashMap insert is last-write-wins; this test pins that the
        // second entry is the one retained (important for classifiers
        // that read `tenant(id).depth`).
        let first = TenantSnap {
            id: Uuid::from_u128(1),
            parent_id: None,
            status: TenantStatus::Active,
            depth: 0,
            self_managed: false,
            path: String::new(),
        };
        let second = TenantSnap {
            id: Uuid::from_u128(1),
            parent_id: None,
            status: TenantStatus::Suspended,
            depth: 5,
            self_managed: true,
            path: String::new(),
        };
        let snap = Snapshot::new(vec![first, second], vec![]);
        let looked_up = snap.tenant(Uuid::from_u128(1)).expect("tenant must exist");
        assert_eq!(looked_up.depth, 5, "last-write-wins: second entry's depth");
        assert_eq!(looked_up.status, TenantStatus::Suspended);
    }

    #[test]
    fn closure_edge_direction_matters() {
        let snap = Snapshot::new(vec![t(1, None, 0), t(2, Some(1), 1)], vec![c(1, 2)]);
        assert!(snap.has_closure_edge(Uuid::from_u128(1), Uuid::from_u128(2)));
        assert!(
            !snap.has_closure_edge(Uuid::from_u128(2), Uuid::from_u128(1)),
            "reverse direction must not match"
        );
    }
}

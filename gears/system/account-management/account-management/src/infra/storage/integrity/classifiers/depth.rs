//! Check stored depth and absolute path against the same rooted parent chain.
//! Orphan and cycle classifiers handle chains without a reachable root.

use crate::domain::tenant::integrity::{IntegrityCategory, Violation};

use super::super::snapshot::Snapshot;

pub(super) fn classify(snap: &Snapshot) -> Vec<Violation> {
    let mut out = Vec::new();
    for t in snap.tenants() {
        let Some((depth, path)) = snap.derived_position(t.id) else {
            continue;
        };
        if usize::try_from(t.depth) != Ok(depth) {
            out.push(Violation {
                category: IntegrityCategory::DepthMismatch,
                tenant_id: Some(t.id),
                details: format!(
                    "tenant {} stored depth {} but walk yields {depth}",
                    t.id, t.depth
                ),
            });
        }
        if t.path != path {
            out.push(Violation {
                category: IntegrityCategory::PathMismatch,
                tenant_id: Some(t.id),
                details: format!("tenant {} path disagrees with its parent chain", t.id),
            });
        }
    }
    out
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::domain::tenant::model::TenantStatus;
    use crate::infra::storage::integrity::snapshot::TenantSnap;
    use crate::infra::storage::integrity::snapshot::test_path;
    use uuid::Uuid;

    fn t(id: u128, parent: Option<u128>, depth: i32) -> TenantSnap {
        TenantSnap {
            id: Uuid::from_u128(id),
            parent_id: parent.map(Uuid::from_u128),
            status: TenantStatus::Active,
            depth,
            self_managed: false,
            path: match parent {
                None => test_path(&[id]),
                Some(p) => test_path(&[p, id]),
            },
        }
    }

    #[test]
    fn empty_input_yields_no_violations() {
        let snap = Snapshot::new(vec![], vec![]);
        assert!(classify(&snap).is_empty());
    }

    #[test]
    fn correct_depths_yield_no_violations() {
        let snap = Snapshot::new(
            vec![
                t(1, None, 0),
                t(2, Some(1), 1),
                TenantSnap {
                    path: test_path(&[1, 2, 3]),
                    ..t(3, Some(2), 2)
                },
            ],
            vec![],
        );
        assert!(classify(&snap).is_empty());
    }

    #[test]
    fn corrupted_parent_does_not_make_a_correct_child_path_invalid() {
        let mut root = t(1, None, 0);
        root.path = test_path(&[99, 1]);
        let snap = Snapshot::new(vec![t(2, Some(1), 1), root], vec![]);
        let violations = classify(&snap);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].category, IntegrityCategory::PathMismatch);
        assert_eq!(violations[0].tenant_id, Some(Uuid::from_u128(1)));
    }

    #[test]
    fn single_depth_mismatch_is_reported() {
        let snap = Snapshot::new(
            vec![t(1, None, 0), t(2, Some(1), 5)], // expected 1, stored 5
            vec![],
        );
        let v = classify(&snap);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].category, IntegrityCategory::DepthMismatch);
        assert_eq!(v[0].tenant_id, Some(Uuid::from_u128(2)));
    }

    #[test]
    fn root_depth_mismatch_is_reported() {
        let snap = Snapshot::new(vec![t(1, None, 7)], vec![]);
        let v = classify(&snap);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].tenant_id, Some(Uuid::from_u128(1)));
    }

    #[test]
    fn cycle_members_are_not_double_reported() {
        let snap = Snapshot::new(vec![t(1, Some(2), 0), t(2, Some(1), 0)], vec![]);
        assert!(classify(&snap).is_empty());
    }

    #[test]
    fn orphan_child_does_not_cause_depth_violation() {
        // tenant 2 has parent 99 which is missing — handled by orphan classifier;
        // depth must not double-report.
        let snap = Snapshot::new(vec![t(2, Some(99), 1)], vec![]);
        assert!(classify(&snap).is_empty());
    }
}

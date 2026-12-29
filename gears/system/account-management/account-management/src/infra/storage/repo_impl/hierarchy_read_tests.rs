use super::*;

const ROOT: Uuid = Uuid::from_u128(1);

fn row(id: u128, parent: u128, status: TenantStatus) -> DescendantRow {
    DescendantRow {
        id: Uuid::from_u128(id),
        tenant: Some(DescendantTenant {
            parent_id: Some(Uuid::from_u128(parent)),
            status,
            self_managed: false,
            tenant_type_uuid: Uuid::nil(),
            depth: 1,
        }),
    }
}

#[test]
fn rows_with_every_parent_are_whole() {
    use TenantStatus::{Active, Suspended};
    assert!(is_whole(ROOT, &[]));
    assert!(is_whole(ROOT, &[row(3, 2, Active), row(2, 1, Suspended)]));
    assert!(!is_whole(ROOT, &[row(3, 2, Active)]));
}

/// root 1 -> suspended 2 -> 3 -> 4, read with the filter `[Active]`. The
/// first statement returned 3; then 3 became suspended and 4 active, and the
/// second statement returned 3 again, as a parent of 4.
#[test]
fn a_tenant_that_both_statements_return_is_not_whole() {
    use TenantStatus::{Active, Suspended};
    let rows = [
        row(3, 2, Active),
        row(2, 1, Suspended),
        row(3, 2, Suspended),
    ];
    assert!(!is_whole(ROOT, &rows));
}

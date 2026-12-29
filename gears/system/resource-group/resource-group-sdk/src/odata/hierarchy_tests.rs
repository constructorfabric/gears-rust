// Created: 2026-04-16 by Constructor Tech
use super::*;

// TC-ODATA-04: HierarchyFilterField names + kinds
#[test]
fn hierarchy_filter_field_names_and_kinds() {
    assert_eq!(
        HierarchyFilterField::HierarchyDepth.name(),
        "hierarchy/depth"
    );
    assert_eq!(HierarchyFilterField::HierarchyDepth.kind(), FieldKind::I64);

    assert_eq!(HierarchyFilterField::Type.name(), "type");
    assert_eq!(HierarchyFilterField::Type.kind(), FieldKind::String);

    assert_eq!(HierarchyFilterField::FIELDS.len(), 2);
}

/// The published operators are the ones hierarchy reads evaluate.
#[test]
fn hierarchy_filter_field_published_ops() {
    let depth = HierarchyFilterField::HierarchyDepth;
    for op in [
        FilterOp::Eq,
        FilterOp::Ne,
        FilterOp::Gt,
        FilterOp::Ge,
        FilterOp::Lt,
        FilterOp::Le,
    ] {
        assert!(depth.serves(op), "{op}");
    }
    assert!(!depth.serves(FilterOp::In));

    let ty = HierarchyFilterField::Type;
    for op in [FilterOp::Eq, FilterOp::Ne, FilterOp::In] {
        assert!(ty.serves(op), "{op}");
    }
    assert!(!ty.serves(FilterOp::Contains));
}

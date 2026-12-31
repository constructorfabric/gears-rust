use uuid::Uuid;

use super::*;

fn id() -> TenantId {
    TenantId(Uuid::from_u128(7))
}

#[test]
fn tenant_not_found_carries_type_and_id() {
    let err = tenant_not_found(id());
    assert!(matches!(err, CanonicalError::NotFound { .. }));
    assert_eq!(err.resource_type(), Some(TENANT_RESOURCE_TYPE));
    assert_eq!(err.resource_name(), Some(id().to_string().as_str()));
    assert!(is_tenant_not_found(&err));
    assert_eq!(not_found_tenant_id(&err), Some(id()));
}

#[test]
fn not_found_of_another_resource_is_not_absence() {
    #[resource_error(gts_id!("cf.core.other.thing.v1~"))]
    struct Other;

    let err = Other::not_found("x")
        .with_resource(id().to_string())
        .create();
    assert!(!is_tenant_not_found(&err));
    assert_eq!(not_found_tenant_id(&err), None);
}

#[test]
fn tenant_not_found_without_a_tenant_id_is_not_absence() {
    let err = TenantResource::not_found("x")
        .with_resource("not-a-uuid")
        .create();
    assert!(!is_tenant_not_found(&err));
}

#[test]
fn other_categories_are_not_absence() {
    assert!(!is_tenant_not_found(&invalid_cursor()));
    assert!(!is_tenant_not_found(
        &CanonicalError::internal("x").create()
    ));
    assert!(!is_tenant_not_found(
        &CanonicalError::service_unavailable().create()
    ));
}

#[test]
fn invalid_cursor_is_invalid_argument_with_its_reason() {
    let err = invalid_cursor();
    assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
    assert!(format!("{err:?}").contains(INVALID_CURSOR));
}

#[test]
fn max_descendants_exceeded_is_a_failed_precondition_with_its_type() {
    let err = max_descendants_exceeded(id(), 3);
    assert_eq!(err.resource_type(), Some(TENANT_RESOURCE_TYPE));
    assert_eq!(err.resource_name(), Some(id().to_string().as_str()));
    let CanonicalError::FailedPrecondition { ctx, .. } = err else {
        panic!("expected FailedPrecondition, got {err:?}");
    };
    assert_eq!(ctx.violations.len(), 1);
    // The value is what callers match on.
    assert_eq!(ctx.violations[0].type_, "MAX_DESCENDANTS_EXCEEDED");
    assert_eq!(ctx.violations[0].subject, "max_descendants");
}

#[test]
fn deadline_exceeded_category() {
    assert!(matches!(
        deadline_exceeded("late"),
        CanonicalError::DeadlineExceeded { .. }
    ));
}

#[test]
fn an_answer_about_the_asked_tenant_passes() {
    let other = TenantId(Uuid::from_u128(8));
    assert!(check_answered_tenants(&[id()], [id()]).is_ok());
    // A batch may answer a part of what was asked, or nothing.
    assert!(check_answered_tenants(&[id(), other], [other]).is_ok());
    assert!(check_answered_tenants(&[id(), other], []).is_ok());
    assert!(check_answered_tenants(&[], []).is_ok());
}

#[test]
fn an_answer_about_another_tenant_is_internal() {
    let other = TenantId(Uuid::from_u128(8));
    let third = TenantId(Uuid::from_u128(9));
    for err in [
        check_answered_tenants(&[id()], [other]).unwrap_err(),
        check_answered_tenants(&[id(), other], [id(), third]).unwrap_err(),
        check_answered_tenants(&[], [id()]).unwrap_err(),
    ] {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        assert!(!is_tenant_not_found(&err));
    }
}

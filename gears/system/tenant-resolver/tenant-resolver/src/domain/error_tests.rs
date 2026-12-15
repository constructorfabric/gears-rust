use tenant_resolver_sdk::{TenantId, is_tenant_not_found, tenant_not_found};
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use super::{DomainError, normalize_backend_error};

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.other.thing.v1~"))]
struct Other;

const SECRET: &str = "token=s3cr3t";

#[test]
fn a_tenant_not_found_keeps_its_id() {
    let id = TenantId(Uuid::from_u128(7));
    let out = normalize_backend_error(&tenant_not_found(id));
    assert!(is_tenant_not_found(&out), "{out:?}");
    assert_eq!(out.resource_name(), Some(id.to_string().as_str()));
}

#[test]
fn documented_categories_keep_their_category_with_fixed_text() {
    let invalid = Other::invalid_argument()
        .with_field_violation("x", SECRET, "BAD")
        .create();
    let unavailable = CanonicalError::service_unavailable()
        .with_detail(SECRET)
        .with_retry_after_seconds(7)
        .create();
    let denied = Other::permission_denied().with_reason(SECRET).create();

    let out = normalize_backend_error(&invalid);
    assert!(
        matches!(out, CanonicalError::InvalidArgument { .. }),
        "{out:?}"
    );
    let out = normalize_backend_error(&unavailable);
    assert!(
        matches!(out, CanonicalError::ServiceUnavailable { .. }),
        "{out:?}"
    );
    assert_eq!(out.retry_after_seconds(), Some(7));
    let out = normalize_backend_error(&denied);
    assert!(
        matches!(out, CanonicalError::PermissionDenied { .. }),
        "{out:?}"
    );

    for err in [invalid, unavailable, denied] {
        let out = format!("{:?}", normalize_backend_error(&err));
        assert!(!out.contains("s3cr3t"), "{out}");
    }
}

#[test]
fn a_deadline_of_the_plugin_is_internal() {
    let out = normalize_backend_error(&tenant_resolver_sdk::error::deadline_exceeded(SECRET));
    assert!(matches!(out, CanonicalError::Internal { .. }), "{out:?}");
}

#[test]
fn anything_else_is_internal_with_fixed_text() {
    for err in [
        CanonicalError::internal(SECRET).create(),
        Other::not_found(SECRET).with_resource("thing").create(),
        CanonicalError::unauthenticated()
            .with_reason(SECRET)
            .create(),
        Other::already_exists(SECRET)
            .with_resource("thing")
            .create(),
    ] {
        let out = normalize_backend_error(&err);
        assert!(matches!(out, CanonicalError::Internal { .. }), "{out:?}");
        assert!(!format!("{out:?}").contains("s3cr3t"), "{out:?}");
    }
}

#[test]
fn reason_codes_tell_selection_failures_apart() {
    let cases = [
        (
            DomainError::TypesRegistryUnavailable(SECRET.into()),
            "registry_unavailable",
        ),
        (
            DomainError::PluginNotFound { vendor: "v".into() },
            "plugin_not_found",
        ),
        (
            DomainError::InvalidPluginInstance {
                gts_id: "g".into(),
                reason: SECRET.into(),
            },
            "invalid_plugin_instance",
        ),
        (
            DomainError::PluginUnavailable {
                gts_id: "g".into(),
                reason: SECRET.into(),
            },
            "plugin_unavailable",
        ),
        (DomainError::Internal(SECRET.into()), "internal"),
    ];
    for (err, reason) in cases {
        assert_eq!(err.reason(), reason);
        let out = format!("{:?}", err.into_canonical());
        assert!(!out.contains("s3cr3t"), "{out}");
    }
}

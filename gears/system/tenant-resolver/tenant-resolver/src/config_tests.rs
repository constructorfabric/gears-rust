//! Tests of [`TenantResolverConfig`] parsing and validation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::json;

use super::*;

fn parse(value: serde_json::Value) -> TenantResolverConfig {
    serde_json::from_value(value).unwrap()
}

#[test]
fn rest_is_off_with_a_64_kib_limit_by_default() {
    let cfg = parse(json!({}));
    assert_eq!(cfg.vendor, "constructorfabric");
    assert!(!cfg.rest.enabled);
    assert_eq!(cfg.rest.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
    cfg.validate().unwrap();
}

#[test]
fn unknown_fields_are_refused() {
    assert!(serde_json::from_value::<TenantResolverConfig>(json!({ "vendr": "x" })).is_err());
    assert!(
        serde_json::from_value::<TenantResolverConfig>(json!({ "rest": { "enable": true } }))
            .is_err()
    );
}

#[test]
fn the_limit_must_be_between_1_and_1_mib_naming_its_path() {
    for bytes in [0, MAX_BODY_BYTES_CEILING + 1] {
        let err = parse(json!({ "rest": { "max_body_bytes": bytes } }))
            .validate()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("gears.tenant-resolver.config.rest.max_body_bytes"),
            "{err}"
        );
    }
    parse(json!({ "rest": { "max_body_bytes": MAX_BODY_BYTES_CEILING } }))
        .validate()
        .unwrap();
}

#[test]
fn an_enabled_surface_must_fit_the_largest_lookup() {
    let too_small = parse(json!({
        "rest": { "enabled": true, "max_body_bytes": MAX_GET_TENANTS_BODY_BYTES - 1 }
    }));
    let err = too_small.validate().unwrap_err().to_string();
    assert!(err.contains("rest.max_body_bytes"), "{err}");
    assert!(err.contains("rest.enabled"), "{err}");

    parse(json!({ "rest": { "enabled": true, "max_body_bytes": MAX_GET_TENANTS_BODY_BYTES } }))
        .validate()
        .unwrap();
    // A disabled surface accepts any limit in bounds.
    parse(json!({ "rest": { "max_body_bytes": 1 } }))
        .validate()
        .unwrap();
}

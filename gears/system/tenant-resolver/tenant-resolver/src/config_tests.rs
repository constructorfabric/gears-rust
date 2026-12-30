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
fn the_body_limit_must_be_positive() {
    parse(json!({ "rest": { "max_body_bytes": 1 } }))
        .validate()
        .expect("REST disabled");
    let err = parse(json!({ "rest": { "max_body_bytes": 0 } }))
        .validate()
        .expect_err("zero body limit");
    assert!(
        err.to_string()
            .contains("gears.tenant-resolver.config.rest.max_body_bytes"),
        "{err}"
    );
}

#[test]
fn enabled_rest_must_fit_a_full_sdk_lookup() {
    let config =
        |bytes: usize| parse(json!({ "rest": { "enabled": true, "max_body_bytes": bytes } }));
    let err = config(MAX_GET_TENANTS_REQUEST_BYTES - 1)
        .validate()
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("gears.tenant-resolver.config.rest.max_body_bytes")
    );
    config(MAX_GET_TENANTS_REQUEST_BYTES).validate().unwrap();
    config(2 * 1024 * 1024).validate().unwrap();
}

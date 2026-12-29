#![allow(clippy::expect_used)]

use serde_json::json;

use super::{AuthNResolverConfig, DEFAULT_MAX_BODY_BYTES};

fn parse(value: serde_json::Value) -> AuthNResolverConfig {
    serde_json::from_value(value).expect("config")
}

#[test]
fn the_rest_surface_is_off_with_a_64_kib_limit_by_default() {
    let config = parse(json!({}));

    assert!(!config.rest.enabled);
    assert_eq!(config.rest.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
    assert_eq!(DEFAULT_MAX_BODY_BYTES, 65_536);
    config.validate().expect("defaults are valid");
}

#[test]
fn the_rest_surface_is_configured_under_rest() {
    let config = parse(json!({ "rest": { "enabled": true, "max_body_bytes": 1024 } }));

    assert!(config.rest.enabled);
    assert_eq!(config.rest.max_body_bytes, 1024);
}

#[test]
fn an_unknown_rest_key_is_refused() {
    let err = serde_json::from_value::<AuthNResolverConfig>(json!({ "rest": { "enable": true } }))
        .expect_err("unknown key");

    assert!(err.to_string().contains("enable"), "{err}");
}

#[test]
fn the_body_limit_must_be_positive() {
    for bytes in [1, 2 * 1024 * 1024] {
        parse(json!({ "rest": { "enabled": true, "max_body_bytes": bytes } }))
            .validate()
            .expect("positive limit");
    }
    let err = parse(json!({ "rest": { "max_body_bytes": 0 } }))
        .validate()
        .expect_err("zero body limit");
    assert!(
        err.to_string()
            .contains("gears.authn-resolver.config.rest.max_body_bytes"),
        "{err}"
    );
}

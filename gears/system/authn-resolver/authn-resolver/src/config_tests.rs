#![allow(clippy::expect_used)]

use serde_json::json;

use authn_resolver_sdk::MAX_AUTHENTICATION_REQUEST_BYTES;

use super::{AuthNResolverConfig, DEFAULT_MAX_BODY_BYTES, MAX_BODY_BYTES_CEILING};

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
    let config = parse(json!({ "rest": { "enabled": true, "max_body_bytes": 48_000 } }));

    assert!(config.rest.enabled);
    assert_eq!(config.rest.max_body_bytes, 48_000);
}

#[test]
fn an_unknown_rest_key_is_refused() {
    let err = serde_json::from_value::<AuthNResolverConfig>(json!({ "rest": { "enable": true } }))
        .expect_err("unknown key");

    assert!(err.to_string().contains("enable"), "{err}");
}

#[test]
fn the_body_limit_bounds_are_inclusive() {
    for bytes in [1, MAX_BODY_BYTES_CEILING] {
        parse(json!({ "rest": { "max_body_bytes": bytes } }))
            .validate()
            .unwrap_or_else(|err| panic!("{bytes} with REST off: {err:#}"));
    }
    for bytes in [MAX_AUTHENTICATION_REQUEST_BYTES, MAX_BODY_BYTES_CEILING] {
        parse(json!({ "rest": { "enabled": true, "max_body_bytes": bytes } }))
            .validate()
            .unwrap_or_else(|err| panic!("{bytes} with REST on: {err:#}"));
    }
}

/// Serving REST needs room for the largest request the contract accepts.
#[test]
fn an_enabled_rest_surface_needs_the_largest_authentication_request() {
    let config = parse(json!({
        "rest": { "enabled": true, "max_body_bytes": MAX_AUTHENTICATION_REQUEST_BYTES - 1 }
    }));

    let err = config.validate().expect_err("below the minimum");

    assert!(
        err.to_string()
            .contains("gears.authn-resolver.config.rest.max_body_bytes"),
        "{err}"
    );
}

#[test]
fn a_body_limit_out_of_range_names_its_path() {
    for bytes in [0, MAX_BODY_BYTES_CEILING + 1] {
        let config = parse(json!({ "rest": { "max_body_bytes": bytes } }));

        let err = config.validate().expect_err("out of range");

        assert!(
            err.to_string()
                .contains("gears.authn-resolver.config.rest.max_body_bytes"),
            "{err}"
        );
    }
}

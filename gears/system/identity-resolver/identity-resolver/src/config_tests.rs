use serde_json::json;

use super::*;

fn parse(value: serde_json::Value) -> IdentityResolverConfig {
    serde_json::from_value(value).expect("config")
}

#[test]
fn by_default_the_platform_vendor_is_selected_and_rest_is_off() {
    let config = parse(json!({}));

    assert_eq!(config.vendor, "constructorfabric");
    assert_eq!(config.plugin_timeout(), Duration::from_secs(5));
    assert!(!config.rest.enabled);
    assert_eq!(config.rest.max_body_bytes, 65_536);
    config.validate().expect("defaults are valid");
}

/// The error names the key, and not its value.
#[test]
fn an_unknown_key_is_refused_by_its_name() {
    let value = "value-sentinel-4b1d";
    for (config, key) in [
        (json!({ "vendr": value }), "vendr"),
        (json!({ "rest": { "enable": value } }), "enable"),
        (json!({ "extra": { "vendor": value } }), "extra"),
    ] {
        let err = serde_json::from_value::<IdentityResolverConfig>(config).expect_err(key);
        let err = err.to_string();
        assert!(err.contains(&format!("unknown field `{key}`")), "{err}");
        assert!(!err.contains(value), "{err}");
    }
}

#[test]
fn the_vendor_and_the_switch_are_read() {
    let config = parse(json!({ "vendor": "acme", "rest": { "enabled": true } }));
    assert_eq!(config.vendor, "acme");
    assert!(config.rest.enabled);
    config.validate().expect("valid");
}

#[test]
fn the_bounds_are_inclusive_and_name_the_setting() {
    let body = |bytes: u64| json!({ "rest": { "max_body_bytes": bytes } });
    let served = |bytes: u64| json!({ "rest": { "enabled": true, "max_body_bytes": bytes } });
    let timeout = |ms: u64| json!({ "plugin_timeout_ms": ms });
    for value in [
        body(5120),
        body(1_048_576),
        served(5120),
        served(1_048_576),
        timeout(100),
        timeout(25_000),
    ] {
        parse(value.clone())
            .validate()
            .unwrap_or_else(|err| panic!("{value}: {err:#}"));
    }
    for (value, setting) in [
        (body(5119), "config.rest.max_body_bytes"),
        (body(1_048_577), "config.rest.max_body_bytes"),
        (served(5119), "config.rest.max_body_bytes"),
        (served(1_048_577), "config.rest.max_body_bytes"),
        (timeout(99), "config.plugin_timeout_ms"),
        (timeout(25_001), "config.plugin_timeout_ms"),
    ] {
        let err = parse(value).validate().expect_err(setting).to_string();
        assert!(
            err.contains(&format!("gears.identity-resolver.{setting}")),
            "{err}"
        );
    }
}

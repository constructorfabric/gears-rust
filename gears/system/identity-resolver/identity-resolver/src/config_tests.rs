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
    assert_eq!(config.directory_vendor(), "constructorfabric");
    assert!(!config.rest.enabled);
    assert!(!config.rest.directory_enabled);
    assert_eq!(config.rest.max_body_bytes, 65_536);
    config.validate().expect("defaults are valid");
}

#[test]
fn an_unknown_key_is_refused() {
    for value in [
        json!({ "vendr": "acme" }),
        json!({ "rest": { "enable": true } }),
        json!({ "directory": { "enabled": true } }),
    ] {
        serde_json::from_value::<IdentityResolverConfig>(value).expect_err("unknown key");
    }
}

#[test]
fn the_directory_has_the_same_vendor_unless_another_one_is_set() {
    let config = parse(json!({ "vendor": "acme" }));
    assert_eq!(config.directory_vendor(), "acme");
    let config = parse(json!({ "vendor": "acme", "directory": { "vendor": "globex" } }));
    assert_eq!(config.directory_vendor(), "globex");
    assert_eq!(config.vendor, "acme");
}

#[test]
fn each_contract_can_be_served_without_the_other() {
    for enabled in [false, true] {
        for directory_enabled in [false, true] {
            let rest = json!({ "enabled": enabled, "directory_enabled": directory_enabled });
            let config = parse(json!({ "rest": rest }));
            config
                .validate()
                .unwrap_or_else(|err| panic!("{rest}: {err:#}"));
        }
    }
}

#[test]
fn the_bounds_are_inclusive_and_name_the_setting() {
    let body = |bytes: u64| json!({ "rest": { "max_body_bytes": bytes } });
    let records = |bytes: u64| {
        let rest = json!({ "directory_enabled": true, "max_body_bytes": bytes });
        json!({ "rest": rest })
    };
    let timeout = |ms: u64| json!({ "plugin_timeout_ms": ms });
    for value in [
        body(1024),
        body(1_048_576),
        records(5120),
        records(1_048_576),
        timeout(100),
        timeout(25_000),
    ] {
        parse(value.clone())
            .validate()
            .unwrap_or_else(|err| panic!("{value}: {err:#}"));
    }
    for (value, setting) in [
        (body(1023), "config.rest.max_body_bytes"),
        (body(1_048_577), "config.rest.max_body_bytes"),
        (records(5119), "config.rest.max_body_bytes"),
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

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a malformed fixture must fail the test immediately"
)]

use std::time::Duration;

use serde_json::json;
use toolkit_contract::runtime::client_options::{Binding, ClientOptions, ConsumedClient};

use super::TypesRegistryClientOptions;
use crate::cache::CacheSettings;
use crate::rest_client::{
    PlatformTypesRegistryApiRestResolvingClient, TypesRegistryApiRestResolvingClient,
};

const PATH: &str = "gears.consumer.clients.consumes.types-registry";

fn parse(value: Option<&serde_json::Value>) -> Result<CacheSettings, String> {
    let options = ClientOptions::new(value, Binding::Remote, PATH);
    let platform = PlatformTypesRegistryApiRestResolvingClient::parse_options(&options)
        .map_err(|e| e.to_string())?;
    let tenant =
        TypesRegistryApiRestResolvingClient::parse_options(&options).map_err(|e| e.to_string())?;
    assert_eq!(platform, tenant, "both clients read one block alike");
    Ok(platform)
}

#[test]
fn omitted_options_keep_the_default_cache() {
    assert_eq!(parse(None).unwrap(), CacheSettings::default());
    assert_eq!(parse(Some(&json!({}))).unwrap(), CacheSettings::default());
    assert_eq!(
        parse(Some(&json!({ "cache": {} }))).unwrap(),
        CacheSettings::default()
    );
}

#[test]
fn each_set_key_overrides_one_default() {
    let settings = parse(Some(&json!({
        "cache": { "freshness_window": "10s", "max_entries": 2048 }
    })))
    .unwrap();
    assert_eq!(
        settings,
        CacheSettings {
            freshness_window: Duration::from_secs(10),
            max_entries: 2048,
            ..CacheSettings::default()
        }
    );

    let all = parse(Some(&json!({
        "cache": {
            "freshness_window": "0s",
            "max_size_bytes": 4096,
            "max_entries": 0,
            "max_identity_entries": 7,
        }
    })))
    .unwrap();
    assert_eq!(
        all,
        CacheSettings {
            freshness_window: Duration::ZERO,
            max_size_bytes: 4096,
            max_entries: 0,
            max_identity_entries: 7,
        }
    );
}

/// `max_size_bytes` takes the provider's `local_client.cache` shapes: an
/// integer byte count or a `ByteSize` string.
#[test]
fn max_size_bytes_takes_an_integer_or_a_size_string() {
    for (value, bytes) in [
        (json!(4096), 4096),
        (json!("4096"), 4096),
        (json!("256KB"), 256 * 1024),
        (json!("64MB"), 64 * 1024 * 1024),
        (json!("1 GiB"), 1024 * 1024 * 1024),
    ] {
        let settings = parse(Some(&json!({ "cache": { "max_size_bytes": value } })))
            .unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(settings.max_size_bytes, bytes, "for {value}");
    }
    for bad in [json!("1TB"), json!("1.5MB"), json!("MB"), json!(-1)] {
        let err = parse(Some(&json!({ "cache": { "max_size_bytes": bad } })))
            .expect_err(&bad.to_string());
        assert!(!err.is_empty(), "{bad}");
    }
}

#[test]
fn unknown_keys_and_wrong_types_are_rejected() {
    for (value, expected) in [
        (json!({ "cahce": {} }), "unknown field `cahce`"),
        (
            json!({ "cache": { "max_entires": 1 } }),
            "unknown field `max_entires`",
        ),
        (json!({ "cache": { "max_entries": -1 } }), "invalid value"),
        (
            json!({ "cache": { "freshness_window": 10 } }),
            "invalid type",
        ),
        (json!({ "cache": { "freshness_window": "soon" } }), ""),
        (json!("cache"), "invalid type"),
    ] {
        let err = parse(Some(&value)).expect_err(&value.to_string());
        assert!(err.contains(expected), "{value}: {err}");
    }
}

#[test]
fn a_local_binding_still_validates() {
    let typo = json!({ "cache": { "max_entires": 1 } });
    let options = ClientOptions::new(Some(&typo), Binding::Local, PATH);
    assert!(PlatformTypesRegistryApiRestResolvingClient::parse_options(&options).is_err());

    let valid = json!({ "cache": { "max_entries": 1 } });
    let options = ClientOptions::new(Some(&valid), Binding::Local, PATH);
    assert_eq!(
        TypesRegistryClientOptions::parse(&options)
            .unwrap()
            .cache
            .max_entries,
        Some(1)
    );
    assert!(TypesRegistryApiRestResolvingClient::parse_options(&options).is_ok());
}

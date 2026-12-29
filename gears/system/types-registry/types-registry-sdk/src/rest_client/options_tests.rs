#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a malformed fixture must fail the test immediately"
)]

use std::time::Duration;

use serde_json::{Value, json};
use toolkit_contract::runtime::client_options::{
    Binding, ClientOptions, ClientOptionsBlock, ConsumedClient,
};

use crate::cache::CacheSettings;
use crate::rest_client::{
    PlatformTypesRegistryApiRestResolvingClient, TypesRegistryApiRestResolvingClient,
};

const PATH: &str = "gears.consumer.clients.consumes.types-registry";

fn parse_for(binding: Binding, value: Option<Value>) -> Result<CacheSettings, String> {
    let block = value.map(ClientOptionsBlock::new);
    let options = ClientOptions::new(block.as_ref(), binding, PATH);
    let platform = PlatformTypesRegistryApiRestResolvingClient::parse_options(&options)
        .map_err(|e| e.to_string());
    let tenant =
        TypesRegistryApiRestResolvingClient::parse_options(&options).map_err(|e| e.to_string());
    let publisher =
        crate::publication::ResolvingClient::parse_options(&options).map_err(|e| e.to_string());
    assert_eq!(platform, tenant, "both clients read one block alike");
    assert_eq!(platform, publisher, "and so does the publisher's");
    platform
}

fn parse(value: Value) -> Result<CacheSettings, String> {
    parse_for(Binding::Remote, Some(value))
}

#[test]
fn omitted_options_keep_the_default_cache() {
    for value in [
        None,
        Some(json!(null)),
        Some(json!({})),
        Some(json!({ "cache": {} })),
        // `cache:` in YAML with every key commented out.
        Some(json!({ "cache": null })),
        Some(json!({ "cache": { "max_entries": null, "max_size_bytes": null } })),
    ] {
        for binding in [Binding::Local, Binding::Remote] {
            assert_eq!(
                parse_for(binding, value.clone()).unwrap(),
                CacheSettings::default(),
                "{value:?}"
            );
        }
    }
}

#[test]
fn each_set_key_overrides_one_default() {
    let settings = parse(json!({
        "cache": { "freshness_window": "10s", "max_entries": 2048 }
    }))
    .unwrap();
    assert_eq!(
        settings,
        CacheSettings {
            freshness_window: Duration::from_secs(10),
            max_entries: 2048,
            ..CacheSettings::default()
        }
    );

    let all = parse(json!({
        "cache": {
            "freshness_window": "0s",
            "max_size_bytes": 4096,
            "max_entries": 0,
            "max_identity_entries": 7,
        }
    }))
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
        let settings = parse(json!({ "cache": { "max_size_bytes": value } }))
            .unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(settings.max_size_bytes, bytes, "for {value}");
    }
}

/// The error names the key, not the value, for either binding.
#[test]
fn unknown_keys_and_invalid_values_are_rejected() {
    for (value, expected) in [
        (json!({ "cahce": {} }), "unknown field `cahce`"),
        (
            json!({ "cache": { "max_entires": 1 } }),
            "`cache`: unknown field `max_entires`",
        ),
        (
            json!({ "cache": { "max_entries": -54321 } }),
            "`cache.max_entries`: invalid value: integer, expected usize",
        ),
        (
            json!({ "cache": { "freshness_window": 54321 } }),
            "`cache.freshness_window`: invalid type: integer, expected a duration",
        ),
        (
            json!({ "cache": { "freshness_window": "54321" } }),
            "`cache.freshness_window`: invalid value: string, expected a duration",
        ),
        (json!("54321"), "invalid type: string"),
        (
            json!({ "cache": { "max_size_bytes": "54321TB" } }),
            "`cache.max_size_bytes`: invalid value",
        ),
        (
            json!({ "cache": { "max_size_bytes": "5.4321MB" } }),
            "`cache.max_size_bytes`: invalid value",
        ),
        (
            json!({ "cache": { "max_size_bytes": -54321 } }),
            "`cache.max_size_bytes`: invalid value",
        ),
    ] {
        for binding in [Binding::Local, Binding::Remote] {
            let err = parse_for(binding, Some(value.clone())).expect_err(&value.to_string());
            assert!(err.contains(expected), "{value}: {err}");
            assert!(!err.contains("4321"), "{value}: {err}");
        }
    }
}

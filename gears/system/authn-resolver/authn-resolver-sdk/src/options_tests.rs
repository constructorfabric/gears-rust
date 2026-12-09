#![allow(clippy::expect_used)]

use std::time::Duration;

use serde_json::json;

use super::AuthNClientOptions;

fn parse(value: serde_json::Value) -> AuthNClientOptions {
    serde_json::from_value(value).expect("options")
}

#[test]
fn the_defaults_are_the_documented_ones() {
    let options = AuthNClientOptions::default();
    let (inbound, s2s) = (&options.cache.inbound, &options.cache.s2s);

    assert_eq!(inbound.max_ttl, Duration::from_secs(300));
    assert_eq!((inbound.max_entries, inbound.max_in_flight), (10_000, 256));
    assert_eq!(s2s.max_ttl, Duration::from_secs(3600));
    assert_eq!(s2s.max_entries, 1024);
    assert_eq!(s2s.safety_margin, Duration::from_secs(30));
    assert_eq!(
        (s2s.min_backoff, s2s.max_backoff),
        (Duration::from_secs(1), Duration::from_secs(60))
    );
    assert_eq!(s2s.acquisition_timeout, Duration::from_secs(30));
    options.validate().expect("defaults are valid");
    assert_eq!(parse(json!({})), options, "an empty block is the defaults");
}

#[test]
fn durations_are_humantime() {
    let options = parse(json!({ "cache": {
        "inbound": { "max_ttl": "45s" },
        "s2s": { "max_ttl": "2h", "safety_margin": "1m", "min_backoff": "500ms",
                 "max_backoff": "2m", "acquisition_timeout": "10s" },
    } }));

    assert_eq!(options.cache.inbound.max_ttl, Duration::from_secs(45));
    assert_eq!(options.cache.s2s.max_ttl, Duration::from_secs(7200));
    assert_eq!(options.cache.s2s.safety_margin, Duration::from_secs(60));
    assert_eq!(options.cache.s2s.min_backoff, Duration::from_millis(500));
    assert_eq!(options.cache.s2s.max_backoff, Duration::from_secs(120));
    assert_eq!(
        options.cache.s2s.acquisition_timeout,
        Duration::from_secs(10)
    );
    options.validate().expect("valid");
}

#[test]
fn zero_ttls_disable_caching_and_are_valid() {
    let options = parse(json!({ "cache": {
        "inbound": { "max_ttl": "0s" }, "s2s": { "max_ttl": "0s" },
    } }));

    assert!(options.cache.inbound.max_ttl.is_zero());
    assert!(options.cache.s2s.max_ttl.is_zero());
    options.validate().expect("0 disables caching");
}

#[test]
fn unknown_keys_and_bare_numbers_are_refused() {
    for value in [
        json!({ "cache": { "inbound": { "ttl": "1s" } } }),
        json!({ "cache": { "s2s": { "max_ttl": 30 } } }),
    ] {
        assert!(serde_json::from_value::<AuthNClientOptions>(value).is_err());
    }
}

#[test]
fn validation_names_the_invalid_option() {
    let cases = [
        (
            json!({ "cache": { "inbound": { "max_ttl": "25h" } } }),
            "cache.inbound.max_ttl",
        ),
        (
            json!({ "cache": { "inbound": { "max_entries": 0 } } }),
            "cache.inbound.max_entries",
        ),
        (
            json!({ "cache": { "inbound": { "max_in_flight": 5000 } } }),
            "cache.inbound.max_in_flight",
        ),
        (
            json!({ "cache": { "s2s": { "max_ttl": "2d" } } }),
            "cache.s2s.max_ttl",
        ),
        (
            json!({ "cache": { "s2s": { "max_entries": 0 } } }),
            "cache.s2s.max_entries",
        ),
        (
            json!({ "cache": { "s2s": { "safety_margin": "2d" } } }),
            "cache.s2s.safety_margin",
        ),
        (
            json!({ "cache": { "s2s": { "min_backoff": "0s" } } }),
            "cache.s2s.min_backoff",
        ),
        (
            json!({ "cache": { "s2s": { "min_backoff": "10s", "max_backoff": "5s" } } }),
            "cache.s2s.max_backoff",
        ),
        (
            json!({ "cache": { "s2s": { "acquisition_timeout": "0s" } } }),
            "cache.s2s.acquisition_timeout",
        ),
    ];
    for (value, field) in cases {
        let err = parse(value).validate().expect_err(field);
        assert_eq!(err.field, field);
        assert!(err.to_string().starts_with(field), "{err}");
    }
}

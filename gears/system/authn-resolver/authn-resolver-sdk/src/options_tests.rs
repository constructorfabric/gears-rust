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

    assert_eq!(inbound.negative.max_entries, 10_000);
    assert_eq!(inbound.negative.max_ttl, Duration::from_secs(30));
    assert_eq!(inbound.acquisition_timeout, Duration::from_secs(35));
    assert_eq!(inbound.max_ttl, Duration::from_secs(300));
    assert_eq!((inbound.max_entries, inbound.max_in_flight), (10_000, 256));
    assert_eq!(s2s.max_ttl, Duration::from_secs(3600));
    assert_eq!(
        (s2s.max_entries, s2s.max_in_flight, s2s.max_backoffs),
        (1024, 256, 1024)
    );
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
        "inbound": { "max_ttl": "45s", "acquisition_timeout": "6s", "negative": {"max_ttl": "5s", "max_entries": 42} },
        "s2s": { "max_ttl": "2h", "safety_margin": "1m", "min_backoff": "500ms",
                 "max_backoff": "2m", "acquisition_timeout": "10s" },
    } }));

    assert_eq!(
        options.cache.inbound.acquisition_timeout,
        Duration::from_secs(6)
    );
    assert_eq!(options.cache.inbound.max_ttl, Duration::from_secs(45));
    assert_eq!(
        options.cache.inbound.negative.max_ttl,
        Duration::from_secs(5)
    );
    assert_eq!(options.cache.inbound.negative.max_entries, 42);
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
            json!({ "cache": { "inbound": { "negative": {"max_entries": 0} } } }),
            "cache.inbound.negative.max_entries",
        ),
        (
            json!({ "cache": { "inbound": { "negative": {"max_ttl": "25h"} } } }),
            "cache.inbound.negative.max_ttl",
        ),
        (
            json!({ "cache": { "inbound": { "acquisition_timeout": "0s" } } }),
            "cache.inbound.acquisition_timeout",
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
            json!({ "cache": { "s2s": { "max_in_flight": 0 } } }),
            "cache.s2s.max_in_flight",
        ),
        (
            json!({ "cache": { "s2s": { "max_backoffs": 0 } } }),
            "cache.s2s.max_backoffs",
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

/// Every bound is inclusive: the bound itself is valid, one step past it is
/// refused under its own name.
#[test]
fn every_bound_is_inclusive() {
    let durations = [
        ("inbound", "max_ttl"),
        ("inbound", "acquisition_timeout"),
        ("s2s", "max_ttl"),
        ("s2s", "safety_margin"),
        ("s2s", "min_backoff"),
        ("s2s", "max_backoff"),
        ("s2s", "acquisition_timeout"),
    ];
    let counts = [
        ("inbound", "max_entries", 100_000),
        ("s2s", "max_entries", 100_000),
        ("inbound", "max_in_flight", 4096),
        ("s2s", "max_in_flight", 4096),
        ("s2s", "max_backoffs", 100_000),
    ];
    let mut cases = Vec::new();
    for (cache, key) in durations {
        // `max_backoff` must stay at least `min_backoff`.
        let section = |value: &str| {
            if key == "min_backoff" {
                json!({ key: value, "max_backoff": "24h" })
            } else {
                json!({ key: value })
            }
        };
        cases.push((cache, key, section("24h"), section("86401s")));
    }
    for (cache, key, max) in counts {
        cases.push((cache, key, json!({ key: max }), json!({ key: max + 1 })));
    }
    for (cache, key, at, past) in cases {
        let field = format!("cache.{cache}.{key}");
        parse(json!({ "cache": { cache: at } }))
            .validate()
            .unwrap_or_else(|err| panic!("{field} at the bound: {err}"));

        let err = parse(json!({ "cache": { cache: past } }))
            .validate()
            .expect_err(&field);

        assert_eq!(err.field, field);
    }
}

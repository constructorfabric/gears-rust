use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use toolkit_contract::wiring::ClientWiring;

use super::{consumer_options, consumer_wiring, deps_with_options, provided_wiring};
use crate::config::ConfigProvider;
use crate::discovery::{Binding, ClientOptions};

struct Gear(Value);

impl ConfigProvider for Gear {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        (gear_name == "orders").then_some(&self.0)
    }
}

fn clients(section: &Value) -> Gear {
    Gear(json!({ "config": {}, "clients": section }))
}

fn error(result: anyhow::Result<impl std::fmt::Debug>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn no_section_keeps_discovery_and_local() {
    let gear = Gear(json!({ "config": { "anything": 1 } }));
    assert!(
        consumer_wiring(&gear, "orders", "billing")
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        provided_wiring(&gear, "orders", "payment_api").unwrap(),
        ClientWiring::Local
    ));
}

#[test]
fn a_consumes_entry_is_read() {
    let gear = clients(&json!({
        "consumes": { "billing": { "timeout": "2s", "endpoint": "http://billing:8080" } }
    }));
    let wiring = consumer_wiring(&gear, "orders", "billing")
        .unwrap()
        .unwrap();
    assert_eq!(wiring.endpoint.as_deref(), Some("http://billing:8080"));
    assert_eq!(wiring.tuning.timeout, Some(Duration::from_secs(2)));
    assert!(
        consumer_wiring(&gear, "orders", "shipping")
            .unwrap()
            .is_none()
    );
}

#[test]
fn defaults_apply_to_every_entry_and_the_entry_wins() {
    let gear = clients(&json!({
        "defaults": {
            "timeout": "5s",
            "max_concurrent_requests": 64,
            "circuit_breaker": { "open_for": "30s", "minimum_calls": 20 },
        },
        "consumes": {
            "billing": { "timeout": "2s", "circuit_breaker": { "open_for": "1m" } },
        },
    }));

    let billing = consumer_wiring(&gear, "orders", "billing")
        .unwrap()
        .unwrap();
    assert_eq!(billing.tuning.timeout, Some(Duration::from_secs(2)));
    assert_eq!(billing.tuning.max_concurrent_requests, Some(64));
    let breaker = billing.tuning.circuit_breaker.unwrap();
    assert_eq!(breaker.open_for(), Duration::from_secs(60));
    assert_eq!(
        breaker.minimum_calls(),
        20,
        "nested keys merge, not replace"
    );

    // A dep with no entry of its own still gets the defaults.
    let shipping = consumer_wiring(&gear, "orders", "shipping")
        .unwrap()
        .unwrap();
    assert_eq!(shipping.tuning.timeout, Some(Duration::from_secs(5)));
    assert!(shipping.endpoint.is_none());
}

/// A client that requires TLS by its own default opts into plaintext only in
/// its own entry, so the reader keeps where `require_tls` came from.
#[test]
fn the_origin_of_require_tls_is_kept() {
    let remote_authn = |own: Option<Value>| {
        let mut entry = json!({ "timeout": "2s" });
        if let Some(own) = own {
            entry["require_tls"] = own;
        }
        clients(&json!({
            "defaults": { "require_tls": false },
            "consumes": { "authn-resolver": entry },
            "provides": { "payment_api": { "transport": "rest", "endpoint": "http://p:1" } },
        }))
    };
    let consumed = |gear: &Gear, dep: &str| {
        let tuning = consumer_wiring(gear, "orders", dep)
            .unwrap()
            .unwrap()
            .tuning;
        (tuning.require_tls, tuning.require_tls_inherited)
    };

    let inherited = remote_authn(None);
    assert_eq!(consumed(&inherited, "authn-resolver"), (Some(false), true));
    // A dep without an entry has only the defaults.
    assert_eq!(consumed(&inherited, "shipping"), (Some(false), true));
    let ClientWiring::Rest { tuning, .. } =
        provided_wiring(&inherited, "orders", "payment_api").unwrap()
    else {
        panic!("expected the REST arm");
    };
    assert!(tuning.require_tls_inherited);

    for (own, value) in [
        (json!(false), Some(false)),
        (json!(true), Some(true)),
        // An explicit null unsets the inherited value.
        (Value::Null, None),
    ] {
        let gear = remote_authn(Some(own));
        assert_eq!(consumed(&gear, "authn-resolver"), (value, false));
    }

    let unset = clients(&json!({ "defaults": { "timeout": "5s" } }));
    assert_eq!(consumed(&unset, "authn-resolver"), (None, false));
}

/// Under `native` a `require_tls: false` is a start-up error wherever it is
/// set, `clients.defaults` included.
#[test]
fn native_refuses_an_inherited_require_tls_false() {
    use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};

    let gear = clients(&json!({
        "defaults": { "require_tls": false },
        "consumes": { "billing": { "timeout": "2s" } },
    }));
    let check = |mode| {
        let tls = ClientTlsContext::new(mode, BTreeMap::new(), None).unwrap();
        super::check_client_tls(&gear, ["orders"], &tls)
    };
    let err = error(check(BetweenProcesses::Native));
    assert!(err.contains("gears.orders.clients.defaults"), "{err}");
    assert!(err.contains("`require_tls: false` contradicts"), "{err}");
    check(BetweenProcesses::None).unwrap();
    check(BetweenProcesses::Mesh).unwrap();
}

/// The start-up TLS check sees every entry, also one no client is wired for,
/// whose `options` are only reported as unread. It neither refuses them nor
/// skips the other keys of the entry.
#[test]
fn the_tls_check_leaves_options_to_the_wiring() {
    use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};

    let context = |mode| ClientTlsContext::new(mode, BTreeMap::new(), None).unwrap();
    for options in [
        json!("hunter2"),
        json!([1]),
        json!({ "any": 1 }),
        json!(null),
    ] {
        let gear = clients(&json!({
            "consumes": { "ghost": { "require_tls": false, "options": options } }
        }));
        super::check_client_tls(&gear, ["orders"], &context(BetweenProcesses::None)).unwrap();
        let err = error(super::check_client_tls(
            &gear,
            ["orders"],
            &context(BetweenProcesses::Native),
        ));
        assert_eq!(
            err,
            "gears.orders.clients.consumes.ghost: `require_tls: false` contradicts \
             `tls.between_processes: native`"
        );
    }

    let malformed = clients(&json!({ "consumes": { "ghost": { "options": "hunter2" } } }));
    assert_eq!(deps_with_options(&malformed, "orders"), ["ghost"]);
    let err = error(consumer_wiring(&malformed, "orders", "ghost"));
    assert_eq!(
        err,
        "gears.orders.clients.consumes.ghost.options must be an object"
    );
}

#[test]
fn a_provides_entry_gets_the_defaults_but_defaults_alone_stay_local() {
    let gear = clients(&json!({
        "defaults": { "timeout": "5s" },
        "provides": { "payment_api": { "transport": "rest", "endpoint": "http://payments:8080" } },
    }));
    let ClientWiring::Rest { endpoint, tuning } =
        provided_wiring(&gear, "orders", "payment_api").unwrap()
    else {
        panic!("expected the REST arm");
    };
    assert_eq!(endpoint, "http://payments:8080");
    assert_eq!(tuning.timeout, Some(Duration::from_secs(5)));

    assert!(matches!(
        provided_wiring(&gear, "orders", "other_api").unwrap(),
        ClientWiring::Local
    ));
}

#[test]
fn unknown_keys_are_rejected_with_their_path() {
    let cases = [
        (
            json!({ "consume": {} }),
            "gears.orders.clients.consume: unknown key",
        ),
        (
            json!({ "defaults": { "timout": "1s" } }),
            "gears.orders.clients.defaults.timout: unknown key",
        ),
        (
            json!({ "consumes": { "billing": { "timout": "1s" } } }),
            "gears.orders.clients.consumes.billing.timout: unknown key",
        ),
    ];
    for (section, expected) in cases {
        let err = error(consumer_wiring(&clients(&section), "orders", "billing"));
        assert!(err.contains(expected), "{err}");
    }

    let err = error(provided_wiring(
        &clients(
            &json!({ "provides": { "payment_api": { "transport": "rest", "endpoint": "http://p:1", "grpc_endpoint": "http://p:2" } } }),
        ),
        "orders",
        "payment_api",
    ));
    assert!(
        err.contains("gears.orders.clients.provides.payment_api.grpc_endpoint: unknown key"),
        "{err}"
    );
}

#[test]
fn nested_settings_reject_unknown_keys() {
    let gear = clients(&json!({
        "consumes": { "billing": { "retry": { "max_attempt": 3 } } }
    }));
    let err = error(consumer_wiring(&gear, "orders", "billing"));
    assert!(
        err.starts_with("gears.orders.clients.consumes.billing:"),
        "{err}"
    );
    assert!(err.contains("max_attempt"), "{err}");
}

/// The SDK, not the reader, checks the block. It never mixes with the tuning.
#[test]
fn a_consumes_entry_carries_its_options_unparsed() {
    let options = json!({ "cache": { "max_entries": 8, "anything": [1] }, "timeout": 5 });
    let gear = clients(&json!({
        "defaults": { "timeout": "5s" },
        "consumes": {
            "billing": { "options": options },
            "unset": { "options": null },
            "empty": { "options": { "cache": {} } },
            "tuned": { "timeout": "1s" },
        }
    }));
    let read = |dep: &str| consumer_wiring(&gear, "orders", dep).unwrap().unwrap();

    let billing = read("billing");
    assert_eq!(billing.tuning.timeout, Some(Duration::from_secs(5)));
    let block = consumer_options(&gear, "orders", "billing").unwrap();
    let path = "gears.orders.clients.consumes.billing";
    assert_eq!(
        ClientOptions::new(Some(&block), Binding::Remote, path).value(),
        Some(&options)
    );

    // `shipping` has only `defaults`, which carry no options.
    for dep in ["unset", "tuned", "shipping"] {
        read(dep);
        assert!(consumer_options(&gear, "orders", dep).is_none(), "{dep}");
    }

    assert_eq!(deps_with_options(&gear, "orders"), ["billing"]);
    assert!(deps_with_options(&gear, "other").is_empty());
}

/// A malformed sibling key of `options` is reported without the options.
#[test]
fn an_entry_error_does_not_quote_the_options() {
    let gear = clients(&json!({
        "consumes": { "billing": { "timeout": 5, "options": { "token": "hunter2" } } }
    }));
    let err = error(consumer_wiring(&gear, "orders", "billing"));
    assert!(
        err.starts_with("gears.orders.clients.consumes.billing:"),
        "{err}"
    );
    assert!(!err.contains("hunter2"), "{err}");
}

#[test]
fn options_are_rejected_outside_a_consumes_entry() {
    let err = error(consumer_wiring(
        &clients(&json!({ "defaults": { "options": {} } })),
        "orders",
        "billing",
    ));
    assert!(
        err.contains("gears.orders.clients.defaults.options: unknown key"),
        "{err}"
    );
    let err = error(provided_wiring(
        &clients(
            &json!({ "provides": { "payment_api": { "transport": "rest", "endpoint": "http://p:1", "options": {} } } }),
        ),
        "orders",
        "payment_api",
    ));
    assert!(
        err.contains("gears.orders.clients.provides.payment_api.options: unknown key"),
        "{err}"
    );
}

#[test]
fn an_endpoint_or_transport_in_defaults_is_rejected() {
    for key in ["endpoint", "grpc_endpoint", "transport"] {
        let gear = clients(&json!({ "defaults": { key: "http://x:1" } }));
        let err = error(consumer_wiring(&gear, "orders", "billing"));
        assert!(
            err.contains(&format!("gears.orders.clients.defaults.{key}: unknown key")),
            "{err}"
        );
    }
}

#[test]
fn non_object_shapes_are_rejected() {
    let cases = [
        (json!("x"), "gears.orders.clients must be an object"),
        (
            json!({ "consumes": "x" }),
            "gears.orders.clients.consumes must be an object",
        ),
        (
            json!({ "consumes": { "billing": "http://billing:8080" } }),
            "gears.orders.clients.consumes.billing must be an object",
        ),
        // Also when no client of the dependency has options.
        (
            json!({ "consumes": { "billing": { "options": "hunter2" } } }),
            "gears.orders.clients.consumes.billing.options must be an object",
        ),
        (
            json!({ "consumes": { "billing": { "options": [1] } } }),
            "gears.orders.clients.consumes.billing.options must be an object",
        ),
    ];
    for (section, expected) in cases {
        let err = error(consumer_wiring(&clients(&section), "orders", "billing"));
        assert_eq!(err, expected);
    }
}

#[test]
fn an_invalid_value_names_the_entry() {
    let gear = clients(&json!({
        "consumes": { "billing": { "endpoint": "billing:8080" } }
    }));
    let err = error(consumer_wiring(&gear, "orders", "billing"));
    assert!(
        err.starts_with("gears.orders.clients.consumes.billing:"),
        "{err}"
    );
    assert!(err.contains("not an absolute URI"), "{err}");
}

/// `grpc_endpoint` may be a Unix socket, `endpoint` may not.
#[test]
#[cfg(unix)]
fn a_unix_socket_is_a_grpc_endpoint_only() {
    let wiring = |key: &str| {
        let gear = clients(&json!({
            "consumes": { "billing": { key: "unix:/run/billing.sock" } }
        }));
        consumer_wiring(&gear, "orders", "billing")
    };
    let wired = wiring("grpc_endpoint").unwrap().unwrap();
    assert_eq!(
        wired.grpc_endpoint.as_deref(),
        Some("unix:/run/billing.sock")
    );
    let err = error(wiring("endpoint"));
    assert!(err.contains("not an absolute URI"), "{err}");
}

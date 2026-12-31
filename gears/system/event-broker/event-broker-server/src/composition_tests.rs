use toolkit::GearRegistry;

#[cfg(not(feature = "oidc-authn"))]
#[test]
fn the_executable_registers_only_the_event_broker_gear() {
    let registry = GearRegistry::discover_and_build().expect("discover binary inventory");
    let names: Vec<_> = registry
        .gears()
        .iter()
        .map(toolkit::registry::GearEntry::name)
        .collect();
    assert_eq!(names, ["event-broker"]);
}

/// The registry orders gears with no dependency between them by hash-map iteration, so the
/// names are sorted before the compare.
#[cfg(feature = "oidc-authn")]
#[test]
fn with_oidc_authn_the_executable_registers_the_broker_and_the_embedded_authn_gears() {
    let registry = GearRegistry::discover_and_build().expect("discover binary inventory");
    let mut names: Vec<_> = registry
        .gears()
        .iter()
        .map(toolkit::registry::GearEntry::name)
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["authn-resolver", "event-broker", "oidc-authn-plugin"]
    );
}

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::bootstrap::{AppConfig, OopCompositionContext, OopCompositionError};

fn config(mode: &str, cluster: &Value) -> AppConfig {
    serde_json::from_value(json!({
        "server":{},
        "oop_http":{"listen_addr":"127.0.0.1:0","advertise_uri":"http://127.0.0.1:1"},
        "gears":{
            "event-broker":{"config":{"mode":mode,"process":{"cluster":cluster}}},
            "cluster-sdk":{"clients":{"consumes":{"cluster":{"grpc_endpoint":"http://127.0.0.1:1"}}}}
        }
    })).expect("test config")
}

fn context() -> OopCompositionContext {
    OopCompositionContext {
        cancel: CancellationToken::new(),
        internal_token_provider: None,
        client_tls: None,
    }
}

#[tokio::test]
async fn the_broker_composes_each_configured_role_without_contacting_a_remote_cluster() {
    for (mode, role) in [
        ("standalone", "event-broker"),
        ("cluster_ingest", "event-broker-ingest"),
        ("cluster_delivery", "event-broker-delivery"),
        ("cluster_dispatcher", "event-broker-dispatcher"),
    ] {
        let broker = config(mode, &json!({"mode":"remote"}));
        let composed = crate::composition::compose_production(&broker, &context())
            .expect("compose remote client without a listener");
        assert_eq!(
            (composed.registration_name.as_str(), composed.clients.len()),
            (role, 2)
        );
        composed
            .cleanup
            .finish()
            .await
            .expect("empty remote cleanup");
    }
}

#[tokio::test]
async fn standalone_memory_transfers_its_workers_to_the_composed_cleanup_owner() {
    let broker = config(
        "standalone",
        &json!({"mode":"memory","profiles":["alpha","beta"]}),
    );
    let runtime = tokio::runtime::Handle::current().metrics();
    let before = runtime.num_alive_tasks();
    let composed =
        crate::composition::compose_production(&broker, &context()).expect("prepare memory");
    assert_eq!(runtime.num_alive_tasks() - before, 2);
    assert_eq!(
        (composed.registration_name.as_str(), composed.clients.len()),
        ("event-broker", 2)
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), composed.cleanup.finish())
        .await
        .expect("bounded join")
        .expect("join memory workers");
    assert_eq!(runtime.num_alive_tasks(), before);
}

#[test]
fn the_executable_rejects_incompatible_process_configuration_before_startup() {
    let mut cases = Vec::new();
    let good = || config("standalone", &json!({"mode":"memory"}));
    let invalid = || config("standalone", &json!({"mode":"memory","profiles":[]}));
    let mut missing = invalid();
    missing.oop_http = None;
    cases.push((missing, "oop_http"));
    let mut disabled = invalid();
    disabled.oop_http.as_mut().expect("HTTP").auth_disabled = true;
    cases.push((disabled, "oop_http.auth_disabled"));
    let mut foreign = invalid();
    foreign.gears.insert("qa-secret-gear".into(), json!({}));
    cases.push((foreign, "gears (move foreign gear sections to the host)"));
    let mut switched_off = good();
    switched_off
        .gears
        .get_mut("event-broker")
        .expect("broker section")["enabled"] = json!(false);
    cases.push((switched_off, "gears.event-broker.enabled must be true"));
    let mut absent = good();
    absent.gears.remove("event-broker");
    cases.push((absent, "gears.event-broker.config"));
    let mut malformed = good();
    malformed
        .gears
        .insert("event-broker".into(), json!({"config":{"mode":"unknown"}}));
    cases.push((malformed, "gears.event-broker.config"));
    for process in [
        Value::Null,
        json!({"cluster":{"mode":"memory"}}),
        json!({"cluster":{"mode":"memory","sweep_interval":"250ms"}}),
    ] {
        let mut misleading = good();
        let config = &mut misleading
            .gears
            .get_mut("event-broker")
            .expect("broker config")["config"];
        config["process"] = process;
        config["publish"] =
            json!({"process.cluster.profiles must be a list of strings": "qa-secret-property"});
        cases.push((misleading, "gears.event-broker.config"));
    }
    let mut process = good();
    process.gears.insert(
        "event-broker".into(),
        json!({"config":{"mode":"standalone","publish":{"max_wait_secs":51}}}),
    );
    cases.push((process, "event-broker.process"));
    for (process, field) in [
        (
            json!({"cluster":{"mode":"memory"},"qa-secret-property":"process.cluster.mode is required"}),
            "event-broker.process only supports the cluster field",
        ),
        (json!({}), "event-broker.process.cluster is required"),
        (
            json!("qa-secret-property"),
            "event-broker.process must be a mapping",
        ),
        (
            json!({"cluster":null}),
            "event-broker.process.cluster must be a mapping",
        ),
    ] {
        let mut cfg = good();
        cfg.gears.get_mut("event-broker").expect("broker config")["config"]["process"] = process;
        cases.push((cfg, field));
    }
    for (cluster, field) in [
        (
            json!({"mode":"memory","profiles":[]}),
            "event-broker.process.cluster.profiles must contain 1 to 64 names",
        ),
        (
            json!({"mode":"memory","profiles":["a","a"]}),
            "event-broker.process.cluster.profiles must contain unique names",
        ),
        (
            json!({"mode":"memory","profiles":["bad/qa-secret-profile"]}),
            "event-broker.process.cluster.profiles must use names matching [a-zA-Z0-9_-]{1,255}",
        ),
        (
            json!({"mode":"memory","sweep_interval":"0s"}),
            "event-broker.process.cluster.sweep_interval must be positive",
        ),
        (
            json!({"mode":"memory","profiles":"qa-secret-profile"}),
            "event-broker.process.cluster.profiles must be a list of strings",
        ),
        (json!({}), "event-broker.process.cluster.mode is required"),
        (
            json!({"mode":"qa-secret-mode","profiles":"qa-secret-profile"}),
            "event-broker.process.cluster.mode must be memory or remote",
        ),
        (
            json!({"a-qa-secret-property":"process.cluster.mode is required","mode":"qa-secret-mode"}),
            "event-broker.process.cluster only supports mode, profiles and sweep_interval",
        ),
        (
            json!({"mode":"qa-secret-mode","z-qa-secret-property":"process.cluster.mode is required"}),
            "event-broker.process.cluster.mode must be memory or remote",
        ),
        (
            json!({"mode":"memory","profiles":["ok",31],"sweep_interval":"qa-secret-duration"}),
            "event-broker.process.cluster.profiles must be a list of strings",
        ),
        (
            json!({"mode":"memory","sweep_interval":"qa-secret-duration"}),
            "event-broker.process.cluster.sweep_interval must be a duration",
        ),
        (
            json!({"mode":"memory","qa-secret-property":"process.cluster.mode is required"}),
            "event-broker.process.cluster only supports mode, profiles and sweep_interval",
        ),
        (
            json!({"mode":"remote","profiles":null,"sweep_interval":null}),
            "event-broker.process.cluster.profiles is only supported in memory mode",
        ),
        (
            json!({"mode":"remote","sweep_interval":null}),
            "event-broker.process.cluster.sweep_interval is only supported in memory mode",
        ),
        (
            json!("qa-secret-property"),
            "event-broker.process.cluster must be a mapping",
        ),
    ] {
        let mut cfg = config("standalone", &cluster);
        cfg.gears.get_mut("event-broker").expect("broker config")["config"]["publish"] =
            json!({"max_wait_secs":51});
        cases.push((cfg, field));
    }
    let mut distributed = config("cluster_delivery", &json!({"mode":"memory","profiles":[]}));
    distributed
        .gears
        .get_mut("event-broker")
        .expect("broker config")["config"]["publish"] = json!({"max_wait_secs":51});
    cases.push((
        distributed,
        "event-broker.process.cluster.mode must be remote for distributed deployment modes",
    ));
    for section in [None, Some(json!({"clients":{}}))] {
        let mut remote = config("standalone", &json!({"mode":"remote"}));
        remote.gears.get_mut("event-broker").expect("broker config")["config"]["publish"] =
            json!({"max_wait_secs":51});
        if let Some(section) = section {
            remote.gears.insert("cluster-sdk".into(), section);
        } else {
            remote.gears.remove("cluster-sdk");
        }
        cases.push((
            remote,
            "gears.cluster-sdk.clients.consumes.cluster.grpc_endpoint",
        ));
    }
    for endpoint in [json!(null), json!(""), json!(9)] {
        let mut remote = config("standalone", &json!({"mode":"remote"}));
        remote.gears.insert(
            "cluster-sdk".into(),
            json!({"clients":{"consumes":{"cluster":{"grpc_endpoint":endpoint}}}}),
        );
        cases.push((
            remote,
            "gears.cluster-sdk.clients.consumes.cluster.grpc_endpoint",
        ));
    }
    for (cfg, field) in cases {
        let error = crate::composition::validate(&cfg)
            .err()
            .expect("invalid composition must fail before starting");
        assert_eq!(error, OopCompositionError::InvalidConfig { field });
    }
}

#[cfg(feature = "oidc-authn")]
#[test]
fn with_oidc_authn_the_composition_admits_the_authn_gear_sections() {
    use super::{Cluster, Plan};
    use crate::cluster_memory::EbMemoryOptions;
    use std::time::Duration;

    let mut embedded = config("standalone", &json!({"mode":"memory"}));
    let broker = &mut embedded
        .gears
        .get_mut("event-broker")
        .expect("broker config")["config"];
    broker["backends"] =
        json!({"main":{"type":"gts.cf.core.events.backend.v1~cf.core.backend.memory.v1~"}});
    broker["backend_routing"] = json!({"gts.cf.core.events.topic.v1~":"main"});
    embedded.gears.insert(
        "authn-resolver".into(),
        json!({"config":{"vendor":"expense-reports"}}),
    );
    embedded
        .gears
        .insert("oidc-authn-plugin".into(), json!({"config":{}}));

    let plan = crate::composition::validate(&embedded).expect("admit the embedded authn sections");
    let Plan { name, cluster } = plan;
    assert_eq!(name, "event-broker");
    let Cluster::Memory(EbMemoryOptions {
        profiles,
        sweep_interval,
        metrics: _, // a trait object: no PartialEq or Debug to assert with
    }) = cluster
    else {
        panic!("expected the Memory cluster plan for mode memory");
    };
    // The default profile list when `profiles` is omitted (config/model.rs:245).
    assert_eq!(profiles, ["event-broker"]);
    // The default sweep interval when `sweep_interval` is omitted (config/model.rs:253).
    assert_eq!(sweep_interval, Duration::from_secs(1));
    crate::composition::check(&embedded).expect("check the embedded authn sections");

    let mut foreign = embedded.clone();
    foreign.gears.insert("qa-secret-gear".into(), json!({}));
    assert_eq!(
        crate::composition::validate(&foreign).err(),
        Some(OopCompositionError::InvalidConfig {
            field: "gears (move foreign gear sections to the host)"
        })
    );
}

#[cfg(not(feature = "oidc-authn"))]
#[test]
fn without_oidc_authn_the_authn_gear_sections_are_foreign() {
    for (gear, section) in [
        (
            "authn-resolver",
            json!({"config":{"vendor":"expense-reports"}}),
        ),
        ("oidc-authn-plugin", json!({"config":{}})),
    ] {
        let mut embedded = config("standalone", &json!({"mode":"memory"}));
        embedded.gears.insert(gear.into(), section);
        assert_eq!(
            crate::composition::validate(&embedded).err(),
            Some(OopCompositionError::InvalidConfig {
                field: "gears (move foreign gear sections to the host)"
            }),
            "{gear}"
        );
    }
}

#[tokio::test]
async fn an_unusable_remote_uri_fails_before_the_factory_returns_a_proxy() {
    let mut remote = config("standalone", &json!({"mode":"remote"}));
    remote.gears.insert(
        "cluster-sdk".into(),
        json!({"clients":{"consumes":{"cluster":{"grpc_endpoint":"not an HTTP URI"}}}}),
    );
    let err = super::compose_production(&remote, &context()).expect_err("reject invalid SDK URI");
    assert_eq!(
        err,
        OopCompositionError::InvalidConfig {
            field: "gears.cluster-sdk.clients.consumes.cluster"
        }
    );
}

/// The process TLS settings in `mode`, with the default bundle `internal`: a CA,
/// as `native` requires of a client.
fn tls_context(
    mode: toolkit::contract_support::runtime::tls::BetweenProcesses,
) -> OopCompositionContext {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use toolkit::contract_support::runtime::tls::{ClientTlsContext, TlsBundle};
    use toolkit_security::tls::TlsBundleSpec;

    // Already installed is fine.
    drop(toolkit_security::tls::configured_provider().install_default());
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().expect("a CA key"))
        .expect("a CA certificate");
    // Read once: the bundle keeps the loaded material and does not reload.
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("ca.crt");
    std::fs::write(&path, ca.pem()).expect("a PEM file");
    let spec =
        TlsBundleSpec::new(None, None, Some(path)).with_reload_interval(std::time::Duration::ZERO);
    let bundle = TlsBundle::load("internal", spec).expect("a valid bundle");
    let bundles = std::collections::BTreeMap::from([("internal".to_owned(), bundle)]);
    OopCompositionContext {
        client_tls: Some(
            ClientTlsContext::new(mode, bundles, Some("internal"))
                .expect("the default bundle is defined"),
        ),
        ..context()
    }
}

fn native_context() -> OopCompositionContext {
    tls_context(toolkit::contract_support::runtime::tls::BetweenProcesses::Native)
}

fn remote_at(endpoint: &str) -> AppConfig {
    remote_with(&json!({"grpc_endpoint":endpoint}))
}

/// Remote mode with `entry` as `gears.cluster-sdk.clients.consumes.cluster`.
fn remote_with(entry: &Value) -> AppConfig {
    let mut remote = config("standalone", &json!({"mode":"remote"}));
    remote.gears.insert(
        "cluster-sdk".into(),
        json!({"clients":{"consumes":{"cluster":entry}}}),
    );
    remote
}

/// Under `tls.between_processes: native` the remote cluster client refuses a
/// plaintext endpoint named by host before any channel exists (ADR-0013), so
/// the platform credential is never sent in cleartext.
#[tokio::test]
async fn native_refuses_a_plaintext_remote_cluster_named_by_host() {
    let err = super::compose_production(
        &remote_at("http://cluster.platform.svc.cluster.local:50051"),
        &native_context(),
    )
    .expect_err("native refuses a plaintext cluster endpoint off the host");
    assert_eq!(
        err,
        OopCompositionError::ClientConstruction {
            component: "remote cluster client"
        }
    );
}

/// Under `native` an `https` cluster endpoint connects over TLS, and a
/// loopback IP literal stays exempt; mode `none` keeps plaintext to a host.
#[tokio::test]
async fn the_remote_cluster_client_follows_the_tls_mode() {
    for (endpoint, ctx) in [
        (
            "https://cluster.platform.svc.cluster.local:50051",
            native_context(),
        ),
        ("http://127.0.0.1:50051", native_context()),
        ("http://cluster.platform.svc.cluster.local:50051", context()),
    ] {
        let composed = super::compose_production(&remote_at(endpoint), &ctx)
            .unwrap_or_else(|err| panic!("{endpoint}: expected a client, got {err:?}"));
        composed
            .cleanup
            .finish()
            .await
            .expect("empty remote cleanup");
    }
}

/// The entry's `require_tls` and `tls.bundle` apply as in the cluster-sdk
/// wiring. In the modes without a plaintext rule of their own, `require_tls:
/// true` refuses an `http` endpoint, a loopback one included, and an undefined
/// bundle is an error in every mode. The test has no Tokio runtime and building
/// a channel needs one, so each refusal comes before a channel exists.
#[test]
fn the_remote_cluster_client_honours_its_own_tls_settings() {
    use toolkit::contract_support::runtime::tls::BetweenProcesses;
    for mode in [
        BetweenProcesses::None,
        BetweenProcesses::Mesh,
        BetweenProcesses::Native,
    ] {
        let mut refused = vec![json!({
            "grpc_endpoint":"https://cluster.platform.svc.cluster.local:50051",
            "tls":{"bundle":"nope"},
        })];
        if mode != BetweenProcesses::Native {
            refused.extend(
                [
                    "http://cluster.platform.svc.cluster.local:50051",
                    "http://127.0.0.1:50051",
                ]
                .map(|endpoint| json!({"grpc_endpoint":endpoint,"require_tls":true})),
            );
        }
        for entry in refused {
            let err = super::compose_production(&remote_with(&entry), &tls_context(mode))
                .err()
                .unwrap_or_else(|| panic!("{mode:?} {entry}: expected a refusal"));
            assert_eq!(
                err,
                OopCompositionError::ClientConstruction {
                    component: "remote cluster client"
                },
                "{mode:?} {entry}"
            );
        }
    }
}

/// `https` satisfies `require_tls`, and a defined bundle is accepted.
#[tokio::test]
async fn an_https_remote_cluster_composes_with_its_own_tls_settings() {
    let entry = json!({
        "grpc_endpoint":"https://cluster.platform.svc.cluster.local:50051",
        "require_tls":true,
        "tls":{"bundle":"internal"},
    });
    let mode = toolkit::contract_support::runtime::tls::BetweenProcesses::None;
    super::compose_production(&remote_with(&entry), &tls_context(mode))
        .expect("an https endpoint with a defined bundle")
        .cleanup
        .finish()
        .await
        .expect("empty remote cleanup");
}

/// A misspelt key in the entry fails the offline check instead of being
/// ignored.
#[test]
fn an_unknown_key_of_the_remote_cluster_entry_is_refused() {
    let entry = json!({"grpc_endpoint":"http://127.0.0.1:1","requires_tls":true});
    let err = super::validate(&remote_with(&entry))
        .err()
        .expect("an unknown key fails validation");
    assert_eq!(
        err,
        OopCompositionError::InvalidConfig {
            field: "gears.cluster-sdk.clients.consumes.cluster"
        }
    );
}

#[cfg(feature = "e2e-flight-control")]
#[tokio::test]
async fn an_invalid_fixture_endpoint_fails_before_either_memory_worker_starts() {
    let broker = config(
        "standalone",
        &json!({"mode":"memory","profiles":["alpha","beta"]}),
    );
    let runtime = tokio::runtime::Handle::current().metrics();
    let before = runtime.num_alive_tasks();
    let result = super::compose_fixture(&broker, &context(), "http://localhost:9000");
    assert_eq!(
        result.expect_err("literal address required"),
        OopCompositionError::InvalidConfig {
            field: "E2E_FLIGHT_CONTROL_ENDPOINT"
        }
    );
    assert_eq!(runtime.num_alive_tasks(), before);
}

#[tokio::test]
async fn the_composed_local_marker_suppresses_embedded_directory_registration_at_gear_init() {
    use std::sync::Arc;

    #[cfg(not(feature = "oidc-authn"))]
    use event_broker::test_support::type_registry::empty_platform_registry_registration;
    #[cfg(feature = "oidc-authn")]
    use event_broker::test_support::type_registry::plugin_base_platform_registry_registration;
    use toolkit::runtime::{DbOptions, RunOptions, ShutdownOptions};

    for with_composition in [false, true] {
        let mut broker = config("cluster_ingest", &json!({"mode":"remote"}));
        broker.gears.get_mut("event-broker").expect("broker config")["config"]["backends"] =
            json!({"main":{"type":"gts.cf.core.events.backend.v1~cf.core.backend.memory.v1~"}});
        broker.gears.get_mut("event-broker").expect("broker config")["config"]["backend_routing"] =
            json!({"gts.cf.core.events.topic.v1~":"main"});
        // The embedded OIDC plugin builds its published instance from its section before any init.
        #[cfg(feature = "oidc-authn")]
        {
            broker
                .gears
                .insert("authn-resolver".into(), json!({"config":{"vendor":"cf"}}));
            broker.gears.insert(
                "oidc-authn-plugin".into(),
                json!({"config":{
                    "vendor": "cf",
                    "priority": 5,
                    "jwt": {
                        "trusted_issuers": [{"issuer": "https://oidc/realms/platform"}],
                        "claim_mapping": {"subject_tenant_id": "tenant_id"},
                    },
                    "s2s_oauth": {
                        "discovery_url": "https://oidc/realms/platform",
                        "default_subject_type": "gts.cf.core.security.subject_user.v1~",
                    },
                }}),
            );
        }
        let composed = super::compose_production(&broker, &context()).expect("compose ingest");
        #[cfg(not(feature = "oidc-authn"))]
        let mut clients = vec![empty_platform_registry_registration()];
        // authn-resolver's plugin schema derives from the toolkit plugin base,
        // which the real types-registry seeds itself.
        #[cfg(feature = "oidc-authn")]
        let mut clients = vec![plugin_base_platform_registry_registration()];
        if with_composition {
            clients.extend(composed.clients);
        }
        let options = RunOptions::new(
            Arc::new(broker),
            DbOptions::None,
            ShutdownOptions::Token(CancellationToken::new()),
            uuid::Uuid::from_u128(1),
        )
        .with_clients(clients);
        let failure = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            toolkit::runtime::run(options),
        )
        .await
        .expect("bounded host init")
        .expect_err("expected gear init preflight");
        let expected = if with_composition {
            "Database is not configured for gear 'event-broker'"
        } else {
            "cannot register with DirectoryService: bound to a wildcard address (0.0.0.0:0) with no `registration.advertise_addr` configured - set one to a routable host"
        };
        assert_eq!(failure.root_cause().to_string(), expected);
        composed
            .cleanup
            .finish()
            .await
            .expect("empty remote cleanup");
    }
}

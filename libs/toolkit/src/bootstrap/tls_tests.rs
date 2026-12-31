use std::path::Path;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};

use super::*;

/// PEM files of a CA and a leaf it issued.
struct Pki {
    dir: tempfile::TempDir,
}

impl Pki {
    fn new() -> Self {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
        let key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(vec!["worker".to_owned()]).unwrap();
        leaf_params.not_after = rcgen::date_time_ymd(2100, 1, 1);
        let leaf = leaf_params.signed_by(&key, &ca).unwrap();
        let mut expired_params = CertificateParams::new(vec!["worker".to_owned()]).unwrap();
        expired_params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        expired_params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        let expired = expired_params.signed_by(&key, &ca).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.crt"), ca.pem()).unwrap();
        std::fs::write(dir.path().join("tls.crt"), leaf.pem()).unwrap();
        std::fs::write(dir.path().join("expired.crt"), expired.pem()).unwrap();
        std::fs::write(dir.path().join("tls.key"), key.serialize_pem()).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    /// `tls.bundles`: `internal` (identity and `ca`) and `public` (identity
    /// only).
    fn bundles_yaml(&self) -> String {
        format!(
            "  bundles:\n    internal:\n      certificate: {crt}\n      private_key: {key}\n      \
             ca: {ca}\n      reload_interval: 0s\n    public:\n      certificate: {crt}\n      \
             private_key: {key}\n",
            crt = self.path("tls.crt"),
            key = self.path("tls.key"),
            ca = self.path("ca.crt"),
        )
    }
}

/// `yaml` after a minimal `server` section (required by `AppConfig`).
fn parse(yaml: &str) -> Result<AppConfig, serde_saphyr::Error> {
    serde_saphyr::from_str(&format!("server:\n  home_dir: /tmp\n{yaml}"))
}

/// Load the settings and check the clients of the linked gear `orders`, as
/// start-up does.
fn load(yaml: &str) -> Result<ProcessTls> {
    load_linked(yaml, &["orders"])
}

fn load_linked(yaml: &str, linked: &[&str]) -> Result<ProcessTls> {
    drop(toolkit_security::tls::configured_provider().install_default());
    let config = parse(yaml).unwrap();
    let tls = ProcessTls::load(&config)?;
    tls.check_clients(&config, linked.iter().copied())?;
    Ok(tls)
}

fn err_of(yaml: &str) -> String {
    format!("{:#}", load(yaml).unwrap_err())
}

#[test]
fn parses_the_full_tls_section() {
    let config = parse(
        "tls:\n  between_processes: native\n  bundles:\n    internal:\n      certificate: \
         /c\n      private_key: /k\n      ca: /ca\n      min_version: tls13\n      \
         reload_interval: 1m\n  client:\n    bundle: internal\n",
    )
    .unwrap();
    let tls = &config.tls;
    assert_eq!(tls.between_processes, BetweenProcesses::Native);
    let bundle = &tls.bundles["internal"];
    assert_eq!(bundle.ca.as_deref(), Some(Path::new("/ca")));
    assert_eq!(
        bundle.min_version,
        toolkit_security::tls::TlsMinVersion::Tls13
    );
    assert_eq!(bundle.reload_interval, std::time::Duration::from_mins(1));
    assert_eq!(tls.client.as_ref().unwrap().bundle, "internal");

    let defaults = parse("tls:\n  bundles:\n    b:\n      ca: /ca\n").unwrap();
    assert_eq!(defaults.tls.between_processes, BetweenProcesses::None);
    assert_eq!(
        defaults.tls.bundles["b"].reload_interval,
        toolkit_security::tls::DEFAULT_RELOAD_INTERVAL
    );
    assert!(AppConfig::default().tls.is_empty());
}

#[test]
fn unknown_keys_and_values_are_refused() {
    for yaml in [
        "tls:\n  between_process: native\n",
        "tls:\n  between_processes: tunnel\n",
        "tls:\n  bundles:\n    b:\n      ca: /ca\n      truststore: /t\n",
        "tls:\n  bundles:\n    b:\n      ca: /ca\n      min_version: tls11\n",
        "tls:\n  client:\n    bundle: b\n    name: x\n",
    ] {
        assert!(parse(yaml).is_err(), "{yaml}");
    }
}

#[test]
fn no_tls_section_loads_mode_none() {
    let tls = load("").unwrap();
    assert_eq!(tls.mode(), BetweenProcesses::None);
    assert!(tls.client_context().bundles().is_empty());
}

#[test]
fn loads_bundles_and_the_default_client_bundle() {
    let pki = Pki::new();
    let tls = load(&format!(
        "tls:\n{}  client:\n    bundle: internal\n",
        pki.bundles_yaml()
    ))
    .unwrap();
    let ctx = tls.client_context();
    assert_eq!(ctx.bundles().len(), 2);
    assert_eq!(ctx.default_bundle().map(|b| b.name()), Some("internal"));
}

#[test]
fn a_bundle_that_does_not_load_stops_start_up() {
    let pki = Pki::new();
    let err = err_of(&format!(
        "tls:\n  bundles:\n    old:\n      certificate: {}\n      private_key: {}\n",
        pki.path("expired.crt"),
        pki.path("tls.key")
    ));
    assert!(err.contains("tls.bundles.old"), "{err}");
    assert!(err.contains("expired"), "{err}");
}

#[test]
fn unknown_bundle_names_are_refused_in_every_mode() {
    let pki = Pki::new();
    let err = err_of(&format!(
        "tls:\n{}  client:\n    bundle: nope\n",
        pki.bundles_yaml()
    ));
    assert!(err.contains("tls.client.bundle"), "{err}");

    for clients in [
        "defaults:\n          tls:\n            bundle: nope\n",
        "consumes:\n          billing:\n            tls:\n              bundle: nope\n",
        "provides:\n          orders_api:\n            transport: rest\n            endpoint: \
         https://orders:8443\n            tls:\n              bundle: nope\n",
    ] {
        let err = err_of(&format!(
            "tls:\n{}gears:\n  orders:\n    clients:\n        {clients}",
            pki.bundles_yaml()
        ));
        assert!(err.contains("gears.orders.clients"), "{err}");
        assert!(err.contains("`nope`"), "{err}");
    }

    let err = err_of(
        "gears:\n  orders:\n    clients:\n      consumes:\n        billing:\n          tls:\n            \
         bundel: internal\n",
    );
    assert!(err.contains("bundel"), "{err}");
}

/// The `native` client checks run at start-up for every configured client.
#[test]
fn native_mode_refusals() {
    let pki = Pki::new();
    let native = |rest: &str| {
        format!(
            "tls:\n  between_processes: native\n{}{rest}",
            pki.bundles_yaml()
        )
    };

    let err = err_of(&native(""));
    assert!(err.contains("tls.client"), "{err}");
    assert!(err.contains("needs a client bundle"), "{err}");

    let err = err_of(&native("  client:\n    bundle: public\n"));
    assert!(err.contains("has no `ca`"), "{err}");

    let with_default = |clients: &str| {
        native(&format!(
            "  client:\n    bundle: internal\ngears:\n  orders:\n    clients:\n      {clients}"
        ))
    };
    let err = err_of(&with_default(
        "consumes:\n        billing:\n          require_tls: false\n",
    ));
    assert!(
        err.contains("gears.orders.clients.consumes.billing"),
        "{err}"
    );
    assert!(err.contains("require_tls: false"), "{err}");

    let err = err_of(&with_default("defaults:\n        require_tls: false\n"));
    assert!(err.contains("gears.orders.clients.defaults"), "{err}");

    let err = err_of(&with_default(
        "consumes:\n        billing:\n          tls:\n            bundle: public\n",
    ));
    assert!(err.contains("has no `ca`"), "{err}");

    // A valid native configuration loads.
    let tls = load(&with_default(
        "consumes:\n        billing:\n          require_tls: true\n",
    ))
    .unwrap();
    assert_eq!(tls.mode(), BetweenProcesses::Native);
}

/// The mode alone declares the mesh. The mesh has no name: a leftover
/// `tls.mesh` is an unknown key, in every mode.
#[test]
fn the_mesh_mode_needs_no_other_key() {
    for mode in ["none", "native", "mesh"] {
        let err = parse(&format!(
            "tls:\n  between_processes: {mode}\n  mesh: istio\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown field `mesh`"), "{err}");
    }
    let tls = load("tls:\n  between_processes: mesh\n").unwrap();
    assert_eq!(tls.mode(), BetweenProcesses::Mesh);
    // Under mesh an unset `require_tls` is false, in a FIPS build too.
    assert!(
        !toolkit_contract::wiring::ClientTuning::default()
            .with_client_tls(Some(tls.client_context()))
            .effective_require_tls()
    );
}

/// A shared config may configure clients of gears another binary links:
/// only the gears linked into this one are checked.
#[test]
fn clients_of_gears_not_linked_are_not_checked() {
    let pki = Pki::new();
    let yaml = format!(
        "tls:\n{}gears:\n  orders:\n    clients:\n      consumes:\n        billing:\n          \
         tls:\n            bundle: nope\n",
        pki.bundles_yaml()
    );
    assert!(load_linked(&yaml, &["orders"]).is_err());
    load_linked(&yaml, &["billing"]).unwrap();
    load_linked(&yaml, &[]).unwrap();
}

/// Start-up accepts every mode once its checks pass (TLS-1 to TLS-3 enforce
/// both): `native` with a client bundle that has a `ca`, and `mesh` with a
/// declared mesh and no TLS at all, pass `load_process_tls`; an incomplete
/// `native` still stops it.
#[test]
fn start_up_accepts_native_and_mesh() {
    drop(toolkit_security::tls::configured_provider().install_default());
    let pki = Pki::new();
    let native = parse(&format!(
        "tls:\n  between_processes: native\n{}  client:\n    bundle: internal\n",
        pki.bundles_yaml()
    ))
    .unwrap();
    let tls = load_process_tls(&native).unwrap();
    assert_eq!(tls.mode(), BetweenProcesses::Native);
    assert!(
        tls.client_context().default_bundle().is_some(),
        "the default client bundle is set"
    );

    let mesh = parse("tls:\n  between_processes: mesh\n").unwrap();
    assert_eq!(
        load_process_tls(&mesh).unwrap().mode(),
        BetweenProcesses::Mesh
    );

    let incomplete = parse(&format!(
        "tls:\n  between_processes: native\n{}",
        pki.bundles_yaml()
    ))
    .unwrap();
    let err = format!("{:#}", load_process_tls(&incomplete).unwrap_err());
    assert!(err.contains("needs a client bundle"), "{err}");
}

#[test]
fn mesh_fips_warning_only_for_mesh_in_a_fips_build() {
    assert!(mesh_fips_warning(BetweenProcesses::Mesh, true).is_some());
    assert!(mesh_fips_warning(BetweenProcesses::Mesh, false).is_none());
    assert!(mesh_fips_warning(BetweenProcesses::Native, true).is_none());
    assert!(mesh_fips_warning(BetweenProcesses::None, true).is_none());
}

/// In the FIPS build, loading `mesh` logs the warning that the channel is
/// outside the binary's FIPS boundary.
#[cfg(feature = "fips")]
#[test]
#[tracing_test::traced_test]
fn mesh_in_the_fips_build_warns_at_start_up() {
    load("tls:\n  between_processes: mesh\n").unwrap();
    assert!(logs_contain("outside this binary's FIPS boundary"));
}

#[tokio::test]
async fn reloaders_stop_on_cancel() {
    let pki = Pki::new();
    let yaml = format!(
        "tls:\n  bundles:\n    polled:\n      ca: {}\n      reload_interval: 10ms\n",
        pki.path("ca.crt")
    );
    let tls = load(&yaml).unwrap();
    let cancel = CancellationToken::new();
    tls.spawn_reloaders(&cancel);
    cancel.cancel();
    tokio::task::yield_now().await;
}

/// The listener side of `oop_http` (ADR-0013): building the server TLS from
/// `oop_http.tls` and the rules for the listener and its advertised URI.
mod oop_listener {
    use toolkit_security::tls::{ClientAuth, TlsBundle};

    use super::*;
    use crate::runtime::tls_test_pki::TestPki;

    /// `full` (identity and `ca`), `no_ca` (identity only) and `trust`
    /// (`ca` only), under `mode`.
    fn context(pki: &TestPki, mode: BetweenProcesses) -> ClientTlsContext {
        let mut bundles = BTreeMap::new();
        bundles.insert("full".to_owned(), pki.server_bundle(true));
        bundles.insert("no_ca".to_owned(), pki.server_bundle(false));
        let trust: Arc<TlsBundle> = pki.client_bundle(None);
        bundles.insert("trust".to_owned(), trust);
        ClientTlsContext::new(mode, bundles, None).unwrap()
    }

    fn listener(bundle: &str, client_auth: ClientAuth) -> ListenerTlsConfig {
        serde_json::from_value(serde_json::json!({
            "bundle": bundle,
            "client_auth": client_auth,
        }))
        .unwrap()
    }

    fn tls_err(pki: &TestPki, bundle: &str, client_auth: ClientAuth) -> String {
        let context = context(pki, BetweenProcesses::None);
        format!(
            "{:#}",
            oop_listener_tls(Some(&listener(bundle, client_auth)), Some(&context)).unwrap_err()
        )
    }

    #[test]
    fn builds_the_server_tls_of_the_named_bundle() {
        let pki = TestPki::new();
        let context = context(&pki, BetweenProcesses::None);
        assert!(oop_listener_tls(None, Some(&context)).unwrap().is_none());
        for mode in [ClientAuth::None, ClientAuth::Optional, ClientAuth::Required] {
            let tls = oop_listener_tls(Some(&listener("full", mode)), Some(&context))
                .unwrap()
                .unwrap();
            assert_eq!(tls.client_auth(), mode);
            assert_eq!(tls.bundle().name(), "server");
            assert_eq!(tls.config().alpn_protocols, vec![b"http/1.1".to_vec()]);
        }
        oop_listener_tls(Some(&listener("no_ca", ClientAuth::None)), Some(&context)).unwrap();
    }

    #[test]
    fn refuses_an_unknown_bundle() {
        let pki = TestPki::new();
        let err = tls_err(&pki, "nope", ClientAuth::None);
        assert!(
            err.contains("oop_http.tls.bundle: TLS bundle `nope` is not defined"),
            "{err}"
        );
        let without_context =
            oop_listener_tls(Some(&listener("full", ClientAuth::None)), None).unwrap_err();
        assert!(without_context.to_string().contains("is not defined"));
    }

    #[test]
    fn refuses_client_auth_without_ca_and_a_bundle_without_identity() {
        let pki = TestPki::new();
        for mode in [ClientAuth::Optional, ClientAuth::Required] {
            let err = tls_err(&pki, "no_ca", mode);
            assert!(err.starts_with("oop_http.tls: "), "{err}");
            assert!(err.contains(&format!("client_auth: {mode}")), "{err}");
            assert!(err.contains("`ca`"), "{err}");
        }
        let err = tls_err(&pki, "trust", ClientAuth::None);
        assert!(
            err.contains("has no `certificate` and `private_key`"),
            "{err}"
        );
    }

    #[test]
    fn oop_http_tls_has_a_closed_shape() {
        let parse = |tls: &str| {
            parse(&format!(
                "oop_http:\n  listen_addr: \"127.0.0.1:0\"\n  tls:\n{tls}"
            ))
        };
        let config = parse("    bundle: internal\n    client_auth: required\n").unwrap();
        let tls = config.oop_http.unwrap().tls.unwrap();
        assert_eq!(tls.bundle, "internal");
        assert_eq!(tls.client_auth, ClientAuth::Required);
        assert!(parse("    bundle: internal\n    min_version: tls13\n").is_err());
        assert!(parse("    bundle: internal\n    client_auth: need\n").is_err());
        assert!(parse("    client_auth: none\n").is_err());
    }

    struct Case<'a> {
        mode: BetweenProcesses,
        listen: &'a str,
        advertise: &'a str,
        explicit: bool,
        tls: bool,
    }

    fn check(pki: &TestPki, case: &Case<'_>) -> Result<()> {
        let server = case.tls.then(|| pki.server_tls(ClientAuth::Required));
        check_oop_listener(&OopListenerCheck {
            mode: case.mode,
            listen_addr: case.listen.parse().unwrap(),
            advertise_uri: case.advertise,
            advertise_explicit: case.explicit,
            tls: server.as_deref(),
        })
    }

    fn refused(pki: &TestPki, case: &Case<'_>, needle: &str) {
        let err = format!("{:#}", check(pki, case).unwrap_err());
        assert!(err.contains(needle), "expected `{needle}` in: {err}");
    }

    const NONE: BetweenProcesses = BetweenProcesses::None;
    const NATIVE: BetweenProcesses = BetweenProcesses::Native;
    const MESH: BetweenProcesses = BetweenProcesses::Mesh;

    #[test]
    fn an_http_advertise_with_tls_is_refused_in_every_mode() {
        let pki = TestPki::new();
        for mode in [NONE, NATIVE, MESH] {
            let case = Case {
                mode,
                listen: "127.0.0.1:8443",
                advertise: "http://127.0.0.1:8443",
                explicit: true,
                tls: true,
            };
            refused(
                &pki,
                &case,
                "oop_http.advertise_uri: `http://127.0.0.1:8443` is not https",
            );
        }
    }

    #[test]
    fn outside_native_https_without_tls_and_tls_with_https_are_accepted() {
        let pki = TestPki::new();
        let cases = [
            // An external TLS terminator in front of a plaintext listener.
            Case {
                mode: NONE,
                listen: "0.0.0.0:8080",
                advertise: "https://orders.gears.svc",
                explicit: true,
                tls: false,
            },
            Case {
                mode: NONE,
                listen: "0.0.0.0:8443",
                advertise: "https://orders.gears.svc:8443",
                explicit: true,
                tls: true,
            },
            // A SAN mismatch outside `native` only warns.
            Case {
                mode: NONE,
                listen: "0.0.0.0:8443",
                advertise: "https://other.gears.svc:8443",
                explicit: true,
                tls: true,
            },
            Case {
                mode: MESH,
                listen: "0.0.0.0:8080",
                advertise: "http://orders.gears.svc:8080",
                explicit: true,
                tls: false,
            },
            // A loopback-only listener is exempt from the mode rules.
            Case {
                mode: MESH,
                listen: "127.0.0.1:8443",
                advertise: "https://127.0.0.1:8443",
                explicit: false,
                tls: true,
            },
        ];
        for case in &cases {
            check(&pki, case).unwrap_or_else(|e| panic!("{} {}: {e:#}", case.mode, case.advertise));
        }
    }

    #[test]
    fn mesh_refuses_tls_on_a_routable_listener() {
        let pki = TestPki::new();
        let case = Case {
            mode: MESH,
            listen: "0.0.0.0:8443",
            advertise: "https://orders.gears.svc:8443",
            explicit: true,
            tls: true,
        };
        refused(
            &pki,
            &case,
            "oop_http.tls: must not be set under `tls.between_processes: mesh`",
        );
    }

    #[test]
    fn native_requires_tls_on_a_routable_listener() {
        let pki = TestPki::new();
        let case = Case {
            mode: NATIVE,
            listen: "0.0.0.0:8080",
            advertise: "https://orders.gears.svc:8080",
            explicit: true,
            tls: false,
        };
        refused(
            &pki,
            &case,
            "oop_http.tls: `tls.between_processes: native` requires TLS",
        );
    }

    #[test]
    fn native_exempts_only_a_loopback_ip_literal_advertise() {
        let pki = TestPki::new();
        for advertise in [
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "https://orders.gears.svc",
        ] {
            let case = Case {
                mode: NATIVE,
                listen: "127.0.0.1:8080",
                advertise,
                explicit: true,
                tls: false,
            };
            check(&pki, &case).unwrap_or_else(|e| panic!("{advertise}: {e:#}"));
        }
        let case = Case {
            mode: NATIVE,
            listen: "127.0.0.1:8080",
            advertise: "http://localhost:8080",
            explicit: true,
            tls: false,
        };
        refused(
            &pki,
            &case,
            "only a loopback IP literal may be advertised without TLS",
        );
    }

    #[test]
    fn native_needs_an_explicit_advertise_matching_a_san_for_a_routable_bind() {
        let pki = TestPki::new();
        for listen in ["0.0.0.0:8443", "[::]:8443", "10.0.0.5:8443"] {
            // The URI derived from the bind address is refused.
            let derived = Case {
                mode: NATIVE,
                listen,
                advertise: "https://127.0.0.1:8443",
                explicit: false,
                tls: true,
            };
            refused(&pki, &derived, "oop_http.advertise_uri: must be set");
        }
        let matching = Case {
            mode: NATIVE,
            listen: "0.0.0.0:8443",
            advertise: "https://orders.gears.svc:8443",
            explicit: true,
            tls: true,
        };
        check(&pki, &matching).unwrap();
        let mismatch = Case {
            advertise: "https://billing.gears.svc:8443",
            ..matching
        };
        refused(
            &pki,
            &mismatch,
            "matches no SAN of the leaf certificate of TLS bundle `server`",
        );
        // A loopback bind under `native` may use the derived https URI.
        let loopback = Case {
            mode: NATIVE,
            listen: "127.0.0.1:8443",
            advertise: "https://127.0.0.1:8443",
            explicit: false,
            tls: true,
        };
        check(&pki, &loopback).unwrap();
    }

    /// A loopback bind under `native` is exempt from the SAN rule, but a
    /// mismatch still warns, as it does outside `native`.
    #[test]
    #[tracing_test::traced_test]
    fn native_loopback_san_mismatch_warns() {
        let pki = TestPki::new();
        let case = Case {
            mode: NATIVE,
            listen: "127.0.0.1:8443",
            advertise: "https://billing.gears.svc:8443",
            explicit: true,
            tls: true,
        };
        check(&pki, &case).unwrap();
        assert!(logs_contain("matches no SAN of the TLS leaf certificate"));
    }

    #[test]
    fn leaf_remaining_validity_is_negative_after_expiry() {
        let pki = TestPki::new();
        let material = pki.server_bundle(true).current();
        let not_after = material.leaf_not_after().unwrap();
        let before = not_after - std::time::Duration::from_secs(60);
        let after = not_after + std::time::Duration::from_secs(30);
        assert!((leaf_remaining_seconds(&material, before).unwrap() - 60.0).abs() < 1e-6);
        assert!((leaf_remaining_seconds(&material, after).unwrap() + 30.0).abs() < 1e-6);
        assert!(leaf_remaining_seconds(&pki.client_bundle(None).current(), before).is_none());
    }

    #[test]
    fn warns_when_required_client_auth_has_no_probe_listener() {
        let pki = TestPki::new();
        let probe: SocketAddr = "127.0.0.1:8081".parse().unwrap();
        let required = pki.server_tls(ClientAuth::Required);
        let optional = pki.server_tls(ClientAuth::Optional);
        assert!(probe_warning(Some(&required), None).is_some());
        assert!(probe_warning(Some(&required), Some(probe)).is_none());
        assert!(probe_warning(Some(&optional), None).is_none());
        assert!(probe_warning(None, None).is_none());
    }
}

/// api-gateway's internal listener in Flight Control (ADR-0013, TLS-2b): the
/// `oop_http` rules under the listener's own config paths, and the `native`
/// refusal of Flight Control without it.
mod internal_listener {
    use toolkit_security::tls::ClientAuth;

    use super::*;
    use crate::runtime::tls_test_pki::TestPki;

    const NONE: BetweenProcesses = BetweenProcesses::None;
    const NATIVE: BetweenProcesses = BetweenProcesses::Native;
    const MESH: BetweenProcesses = BetweenProcesses::Mesh;

    fn check(
        pki: &TestPki,
        mode: BetweenProcesses,
        listen: &str,
        advertise: &str,
        explicit: bool,
        tls: bool,
    ) -> Result<()> {
        let server = tls.then(|| pki.server_tls(ClientAuth::Required));
        check_listener_tls(
            &API_GATEWAY_INTERNAL_LISTENER,
            &ListenerTlsCheck {
                mode,
                listen_addr: listen.parse().unwrap(),
                advertise_uri: advertise,
                advertise_explicit: explicit,
                tls: server.as_deref(),
            },
        )
    }

    fn refused(result: Result<()>, needle: &str) {
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(needle), "expected `{needle}` in: {err}");
    }

    #[test]
    fn builds_the_server_tls_under_its_own_path() {
        let pki = TestPki::new();
        let mut bundles = BTreeMap::new();
        bundles.insert("internal".to_owned(), pki.server_bundle(true));
        let context = ClientTlsContext::new(NONE, bundles, None).unwrap();
        let config: ListenerTlsConfig = serde_json::from_value(
            serde_json::json!({"bundle": "internal", "client_auth": "required"}),
        )
        .unwrap();
        let path = API_GATEWAY_INTERNAL_LISTENER.tls;
        let tls = build_listener_tls(path, Some(&config), Some(&context))
            .unwrap()
            .unwrap();
        assert_eq!(tls.client_auth(), ClientAuth::Required);
        assert!(
            build_listener_tls(path, None, Some(&context))
                .unwrap()
                .is_none()
        );
        let unknown: ListenerTlsConfig =
            serde_json::from_value(serde_json::json!({"bundle": "nope"})).unwrap();
        refused(
            build_listener_tls(path, Some(&unknown), Some(&context)).map(drop),
            "api-gateway.config.internal_tls.bundle: TLS bundle `nope` is not defined",
        );
    }

    #[test]
    fn the_advertise_and_mode_matrix_names_the_internal_settings() {
        let pki = TestPki::new();
        // Accepted.
        for (mode, listen, advertise, explicit, tls) in [
            (NONE, "0.0.0.0:8443", "http://fc-internal:8443", true, false),
            (
                NONE,
                "0.0.0.0:8443",
                "https://orders.gears.svc:8443",
                true,
                true,
            ),
            (
                NATIVE,
                "0.0.0.0:8443",
                "https://orders.gears.svc:8443",
                true,
                true,
            ),
            (
                NATIVE,
                "127.0.0.1:8443",
                "http://127.0.0.1:8443",
                false,
                false,
            ),
            (
                NATIVE,
                "127.0.0.1:8443",
                "https://127.0.0.1:8443",
                false,
                true,
            ),
            (MESH, "0.0.0.0:8443", "http://fc-internal:8443", true, false),
        ] {
            check(&pki, mode, listen, advertise, explicit, tls)
                .unwrap_or_else(|e| panic!("{mode} {listen} {advertise}: {e:#}"));
        }
        // Refused.
        refused(
            check(
                &pki,
                NONE,
                "127.0.0.1:8443",
                "http://127.0.0.1:8443",
                true,
                true,
            ),
            "api-gateway.config.internal_advertise_uri: `http://127.0.0.1:8443` is not https",
        );
        refused(
            check(
                &pki,
                NATIVE,
                "0.0.0.0:8443",
                "https://fc-internal:8443",
                true,
                false,
            ),
            "api-gateway.config.internal_tls: `tls.between_processes: native` requires TLS",
        );
        refused(
            check(
                &pki,
                NATIVE,
                "127.0.0.1:8443",
                "http://localhost:8443",
                true,
                false,
            ),
            "only a loopback IP literal may be advertised without TLS",
        );
        refused(
            check(
                &pki,
                NATIVE,
                "0.0.0.0:8443",
                "https://0.0.0.0:8443",
                false,
                true,
            ),
            "api-gateway.config.internal_advertise_uri: must be set",
        );
        refused(
            check(
                &pki,
                NATIVE,
                "0.0.0.0:8443",
                "https://other.gears.svc:8443",
                true,
                true,
            ),
            "matches no SAN",
        );
        refused(
            check(
                &pki,
                MESH,
                "0.0.0.0:8443",
                "https://orders.gears.svc:8443",
                true,
                true,
            ),
            "api-gateway.config.internal_tls: must not be set under `tls.between_processes: mesh`",
        );
    }

    #[test]
    fn native_refuses_flight_control_without_its_internal_listener() {
        refused(
            check_internal_listener_configured(NATIVE, false),
            "api-gateway.config.internal_bind_addr: `tls.between_processes: native` requires",
        );
        check_internal_listener_configured(NATIVE, true).unwrap();
        check_internal_listener_configured(NONE, false).unwrap();
        check_internal_listener_configured(MESH, false).unwrap();
    }
}

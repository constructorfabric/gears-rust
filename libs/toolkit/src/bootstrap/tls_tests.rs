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

/// A static endpoint that `native` would refuse on every call stops start-up
/// and names its setting; `https`, a local endpoint and the other modes pass.
#[test]
fn native_refuses_a_plaintext_static_endpoint() {
    let pki = Pki::new();
    let fips = toolkit_contract::wiring::ClientTuning::default().effective_require_tls();
    let config = |mode: &str, client: &str| {
        format!(
            "tls:\n  between_processes: {mode}\n{}  client:\n    bundle: internal\n\
             gears:\n  orders:\n    clients:\n      {client}\n",
            pki.bundles_yaml()
        )
    };
    let consumes = |entry: &str| format!("consumes: {{ billing: {{ {entry} }} }}");
    let provides = |transport: &str, endpoint: &str| {
        format!(
            "provides: {{ orders_api: {{ transport: {transport}, endpoint: \"{endpoint}\" }} }}"
        )
    };
    let plain = "http://billing.gears.svc:8080";
    for (client, setting) in [
        (
            consumes(&format!("endpoint: \"{plain}\"")),
            "gears.orders.clients.consumes.billing.endpoint",
        ),
        (
            consumes(&format!(
                "endpoint: \"https://billing:8443\", grpc_endpoint: \"{plain}\""
            )),
            "gears.orders.clients.consumes.billing.grpc_endpoint",
        ),
        (
            consumes("endpoint: \"http://localhost:8080\""),
            "gears.orders.clients.consumes.billing.endpoint",
        ),
        (
            provides("rest", plain),
            "gears.orders.clients.provides.orders_api.endpoint",
        ),
        (
            provides("grpc", plain),
            "gears.orders.clients.provides.orders_api.endpoint",
        ),
        // An explicit `true` drops the loopback exemption.
        (
            consumes("endpoint: \"http://127.0.0.1:8080\", require_tls: true"),
            "gears.orders.clients.consumes.billing.endpoint",
        ),
    ] {
        let err = err_of(&config("native", &client));
        assert!(err.contains(&format!("{setting}: must be https")), "{err}");
        load(&config("mesh", &client)).unwrap();
        load(&config("none", &client)).unwrap();
    }

    load(&config(
        "native",
        &consumes("endpoint: \"https://billing:8443\", grpc_endpoint: \"HTTPS://billing:9443\""),
    ))
    .unwrap();
    // A loopback literal is exempt, except by the FIPS-build default.
    let local = load(&config(
        "native",
        &consumes("endpoint: \"http://127.0.0.1:8080\", grpc_endpoint: \"http://[::1]:9090\""),
    ));
    assert_eq!(local.is_err(), fips, "{local:?}");
}

/// A provided contract over REST needs an `http` or `https` endpoint in every
/// mode; the HTTP client refuses any other on every call. gRPC takes a UDS.
#[test]
fn a_rest_endpoint_that_is_not_http_is_refused_at_start_up() {
    let config = |transport: &str, endpoint: &str| {
        format!(
            "gears:\n  orders:\n    clients:\n      provides:\n        orders_api:\n          \
             transport: {transport}\n          endpoint: \"{endpoint}\"\n"
        )
    };
    for endpoint in ["unix:/run/x.sock", "grpc://billing:50051", "billing:8080"] {
        let err = err_of(&config("rest", endpoint));
        assert!(
            err.contains("gears.orders.clients.provides.orders_api.endpoint: must be an http://"),
            "{err}"
        );
        assert!(!err.contains(endpoint), "{err}");
    }
    load(&config("rest", "HTTP://127.0.0.1:8080")).unwrap();
    load(&config("rest", "https://billing:8443")).unwrap();
    load(&config("grpc", "unix:/run/x.sock")).unwrap();
}

/// Start-up logs the effective mode, also when `tls` is not configured.
#[test]
#[tracing_test::traced_test]
fn start_up_logs_the_effective_mode() {
    load_process_tls(&parse("").unwrap()).unwrap();
    assert!(logs_contain(
        "tls.between_processes: none, tls.secure_profile: false"
    ));
    let mesh = "tls:\n  between_processes: mesh\n  secure_profile: true\n";
    load_process_tls(&parse(mesh).unwrap()).unwrap();
    assert!(logs_contain(
        "tls.between_processes: mesh, tls.secure_profile: true"
    ));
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
    let bundle = Arc::clone(tls.client_context().bundle("polled").unwrap());
    let rotate = || std::fs::copy(Pki::new().path("ca.crt"), pki.path("ca.crt")).unwrap();
    let first = bundle.current().generation();
    let cancel = CancellationToken::new();
    tls.spawn_reloaders(&cancel);
    // The reloader task holds one reference, a poll in flight another. No poll
    // has started: the task first runs at the next await.
    let without_reloader = Arc::strong_count(&bundle) - 1;

    // Running: a changed file is picked up.
    rotate();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while bundle.current().generation() == first {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the reloader picks the change up");

    // Stopped: the task and any poll in flight end, and a change stays pending.
    cancel.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while Arc::strong_count(&bundle) > without_reloader {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the reloader ends on cancel");
    let stopped = bundle.current().generation();
    rotate();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        bundle.current().generation(),
        stopped,
        "no poll after cancel"
    );
    assert!(
        matches!(
            bundle.reload_if_changed(std::time::SystemTime::now()),
            toolkit_security::tls::ReloadOutcome::Reloaded { .. }
        ),
        "the change was there to be picked up"
    );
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
            secure_profile: false,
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
                secure_profile: false,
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

/// The secure installation profile (`tls.secure_profile`, ADR-0013 "Secure
/// installation profile"): the process check at start-up, the listener rule
/// for `oop_http` and the internal listener, and the client requirement.
mod secure_profile {
    use toolkit_contract::runtime::tls::TlsRequirement;
    use toolkit_security::tls::ClientAuth;

    use super::*;
    use crate::runtime::tls_test_pki::TestPki;

    /// `tls.secure_profile: true` under `mode`, with `rest` appended to the
    /// `tls` section.
    fn profile(pki: &Pki, mode: &str, rest: &str) -> String {
        format!(
            "tls:\n  secure_profile: true\n  between_processes: {mode}\n{}{rest}",
            pki.bundles_yaml()
        )
    }

    #[test]
    fn is_off_by_default_and_parses() {
        let config = parse("tls:\n  secure_profile: true\n").unwrap();
        assert!(config.tls.secure_profile);
        assert!(!parse("").unwrap().tls.secure_profile);
        assert!(!load("").unwrap().client_context().secure_profile());
    }

    /// Under `native`, a client bundle without a certificate is refused:
    /// the default bundle at load, a client's own bundle at the client
    /// check.
    #[test]
    fn native_refuses_a_client_bundle_without_a_certificate() {
        let pki = Pki::new();
        // `trust`: `ca` only.
        let trust = format!(
            "    trust:\n      ca: {}\n      reload_interval: 0s\n",
            pki.path("ca.crt")
        );
        let err = err_of(&profile(
            &pki,
            "native",
            &format!("{trust}  client:\n    bundle: trust\n"),
        ));
        assert!(
            err.contains("needs `certificate`, `private_key` and `ca`")
                || err.contains("has no `certificate` and `private_key`"),
            "{err}"
        );

        let err = err_of(&profile(
            &pki,
            "native",
            &format!(
                "{trust}  client:\n    bundle: internal\ngears:\n  orders:\n    clients:\n      \
                 consumes:\n        billing:\n          tls:\n            bundle: trust\n"
            ),
        ));
        assert!(
            err.contains("gears.orders.clients.consumes.billing"),
            "{err}"
        );
        assert!(
            err.contains("has no `certificate` and `private_key`"),
            "{err}"
        );

        // The same bundle outside the profile is accepted.
        load(&format!(
            "tls:\n  between_processes: native\n{}{trust}  client:\n    bundle: internal\n\
             gears:\n  orders:\n    clients:\n      consumes:\n        billing:\n          tls:\n            \
             bundle: trust\n",
            pki.bundles_yaml()
        ))
        .unwrap();

        // A full bundle passes.
        let tls = load(&profile(
            &pki,
            "native",
            "  client:\n    bundle: internal\n",
        ))
        .unwrap();
        assert!(tls.client_context().secure_profile());
    }

    /// `check_secure_profile` itself, as the installation profile calls it.
    #[test]
    fn the_process_check_names_the_default_bundle() {
        let pki = Pki::new();
        let config = parse(&format!(
            "tls:\n  between_processes: native\n{}  client:\n    bundle: public\n",
            pki.bundles_yaml()
        ))
        .unwrap();
        // Without the profile `public` (no `ca`) already fails the mode
        // check, so build the context directly.
        drop(toolkit_security::tls::configured_provider().install_default());
        let bundles = config
            .tls
            .bundles
            .iter()
            .map(|(name, b)| {
                let spec =
                    TlsBundleSpec::new(b.certificate.clone(), b.private_key.clone(), b.ca.clone())
                        .with_reload_interval(std::time::Duration::ZERO);
                (name.clone(), TlsBundle::load(name, spec).unwrap())
            })
            .collect();
        let context =
            ClientTlsContext::new(BetweenProcesses::Native, bundles, Some("public")).unwrap();
        let err = format!("{:#}", check_secure_profile(&context).unwrap_err());
        assert!(
            err.contains("tls.client.bundle: TLS bundle `public`"),
            "{err}"
        );
        let none = ClientTlsContext::new(BetweenProcesses::Native, BTreeMap::new(), None).unwrap();
        let err = format!("{:#}", check_secure_profile(&none).unwrap_err());
        assert!(err.contains("needs a default client bundle"), "{err}");
        check_secure_profile(&ClientTlsContext::default()).unwrap();
    }

    /// Under `none`, the profile makes every inter-process client local-only
    /// (refused at connect time for an endpoint that is not local); `mesh`
    /// and `native` keep their requirement.
    #[test]
    fn none_makes_every_client_local_only() {
        let tls = load("tls:\n  secure_profile: true\n").unwrap();
        let context = tls.client_context();
        assert!(context.local_only());
        // A host rule on top of the TLS requirement, which keeps its own value.
        assert_eq!(context.requirement(Some(false)), TlsRequirement::Optional);
        assert_eq!(context.requirement(Some(true)), TlsRequirement::Required);
        let mut tuning = toolkit_contract::wiring::ClientTuning::default()
            .with_client_tls(Some(context.clone()));
        // Plaintext is opted in explicitly, so the FIPS build runs this too.
        tuning.require_tls = Some(false);
        assert!(tuning.local_only() && !tuning.allows_local_plaintext());
        for endpoint in [
            "https://orders.gears.svc:8443",
            "http://orders.gears.svc:8080",
            "http://localhost:8080",
        ] {
            let err = tuning.apply_to(endpoint).check_tls_scheme().unwrap_err();
            assert!(err.contains("secure profile"), "{endpoint}: {err}");
            let err = context
                .process_grpc_connector("directory", endpoint)
                .unwrap_err();
            assert!(err.contains("secure profile"), "{endpoint}: {err}");
        }
        for endpoint in [
            "http://127.0.0.1:8080",
            "https://[::1]:8443",
            "unix:///run/hub.sock",
        ] {
            tuning.apply_to(endpoint).check_tls_scheme().unwrap();
            context
                .process_grpc_connector("directory", endpoint)
                .unwrap();
        }

        // The profile never loosens a client that requires TLS: plaintext to
        // loopback stays refused, TLS to loopback is allowed.
        let mut strict = tuning;
        strict.require_tls = Some(true);
        assert!(strict.local_only() && strict.effective_require_tls());
        let err = strict
            .apply_to("http://127.0.0.1:8080")
            .check_tls_scheme()
            .unwrap_err();
        assert!(err.contains("https"), "{err}");
        strict
            .apply_to("https://127.0.0.1:8443")
            .check_tls_scheme()
            .unwrap();

        let mesh = load("tls:\n  secure_profile: true\n  between_processes: mesh\n")
            .unwrap()
            .client_context();
        assert!(!mesh.local_only());
        assert_eq!(mesh.requirement(None), TlsRequirement::Optional);
    }

    fn oop_check(
        pki: &TestPki,
        mode: BetweenProcesses,
        listen: &str,
        advertise: &str,
        client_auth: Option<ClientAuth>,
    ) -> Result<()> {
        let server = client_auth.map(|auth| pki.server_tls(auth));
        check_oop_listener(&OopListenerCheck {
            mode,
            listen_addr: listen.parse().unwrap(),
            advertise_uri: advertise,
            advertise_explicit: true,
            tls: server.as_deref(),
            secure_profile: true,
        })
    }

    fn internal_check(
        pki: &TestPki,
        mode: BetweenProcesses,
        listen: &str,
        advertise: &str,
        client_auth: Option<ClientAuth>,
    ) -> Result<()> {
        let server = client_auth.map(|auth| pki.server_tls(auth));
        check_listener_tls(
            &API_GATEWAY_INTERNAL_LISTENER,
            &ListenerTlsCheck {
                mode,
                listen_addr: listen.parse().unwrap(),
                advertise_uri: advertise,
                advertise_explicit: true,
                tls: server.as_deref(),
                secure_profile: true,
            },
        )
    }

    /// The listener refusals of the profile, for `oop_http` and the internal
    /// listener alike: `none` with a listener that is not loopback,
    /// `client_auth: optional` anywhere, and under `native` a routable
    /// listener without `client_auth: required`. Loopback is exempt.
    #[test]
    fn listener_refusals() {
        type Check = fn(&TestPki, BetweenProcesses, &str, &str, Option<ClientAuth>) -> Result<()>;
        let pki = TestPki::new();
        let routable = "https://orders.gears.svc:8443";
        for (check, setting) in [
            (oop_check as Check, "oop_http.listen_addr"),
            (
                internal_check as Check,
                "api-gateway.config.internal_bind_addr",
            ),
        ] {
            let refused = |result: Result<()>, needle: &str| {
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains(needle), "expected `{needle}` in: {err}");
                assert!(err.contains(setting), "expected `{setting}` in: {err}");
            };
            // `none`: no listener beyond loopback, with or without TLS.
            refused(
                check(
                    &pki,
                    BetweenProcesses::None,
                    "0.0.0.0:8443",
                    "http://orders.gears.svc:8443",
                    None,
                ),
                "allows only inter-process listeners bound to a loopback address",
            );
            refused(
                check(
                    &pki,
                    BetweenProcesses::None,
                    "10.0.0.5:8443",
                    routable,
                    Some(ClientAuth::Required),
                ),
                "allows only inter-process listeners bound to a loopback address",
            );
            check(
                &pki,
                BetweenProcesses::None,
                "127.0.0.1:8443",
                "http://127.0.0.1:8443",
                None,
            )
            .unwrap();
            // `optional` is refused, on loopback too.
            for listen in ["0.0.0.0:8443", "127.0.0.1:8443"] {
                refused(
                    check(
                        &pki,
                        BetweenProcesses::Native,
                        listen,
                        routable,
                        Some(ClientAuth::Optional),
                    ),
                    "`client_auth: optional` is refused under the secure profile",
                );
            }
            // `native`: `required` on a routable listener.
            refused(
                check(
                    &pki,
                    BetweenProcesses::Native,
                    "0.0.0.0:8443",
                    routable,
                    Some(ClientAuth::None),
                ),
                "needs `client_auth: required`",
            );
            check(
                &pki,
                BetweenProcesses::Native,
                "0.0.0.0:8443",
                routable,
                Some(ClientAuth::Required),
            )
            .unwrap();
            // A loopback listener stays exempt under `native`.
            check(
                &pki,
                BetweenProcesses::Native,
                "127.0.0.1:8443",
                "http://127.0.0.1:8443",
                None,
            )
            .unwrap();
            // `mesh` adds nothing.
            check(
                &pki,
                BetweenProcesses::Mesh,
                "0.0.0.0:8443",
                "http://orders.gears.svc:8443",
                None,
            )
            .unwrap();
        }
    }
}

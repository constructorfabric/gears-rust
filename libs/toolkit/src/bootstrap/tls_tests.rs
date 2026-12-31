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
    tls.refuse_unenforced_mode().unwrap();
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

/// The `native` client checks run at start-up for every configured client,
/// before the staging refusal.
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

    // A valid native configuration loads, and then the staging refusal
    // stops it.
    let tls = load(&with_default(
        "consumes:\n        billing:\n          require_tls: true\n",
    ))
    .unwrap();
    assert_eq!(tls.mode(), BetweenProcesses::Native);
    let err = tls.refuse_unenforced_mode().unwrap_err().to_string();
    assert!(err.contains("`native` is not enforced yet"), "{err}");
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
    let err = tls.refuse_unenforced_mode().unwrap_err().to_string();
    assert!(err.contains("`mesh` is not enforced yet"), "{err}");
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

#[test]
fn staging_refuses_native_and_mesh() {
    assert!(refuse_unenforced_mode(BetweenProcesses::None).is_ok());
    assert!(refuse_unenforced_mode(BetweenProcesses::Native).is_err());
    assert!(refuse_unenforced_mode(BetweenProcesses::Mesh).is_err());
    let config = parse("tls:\n  between_processes: mesh\n").unwrap();
    assert!(load_process_tls(&config).is_err());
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

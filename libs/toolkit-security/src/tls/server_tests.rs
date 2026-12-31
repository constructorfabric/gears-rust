use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, SanType};

use super::super::bundle::{ReloadOutcome, TlsBundleSpec};
use super::*;

/// A CA and a leaf for `names` it issued, written to a temporary directory.
struct Pki {
    dir: tempfile::TempDir,
    ca: CertifiedIssuer<'static, KeyPair>,
}

impl Pki {
    fn new() -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let pki = Self {
            dir: tempfile::tempdir().unwrap(),
            ca,
        };
        std::fs::write(pki.path("ca.crt"), pki.ca.pem()).unwrap();
        pki.write_leaf(
            &["worker.gears.svc", "*.workers.gears.svc"],
            &["10.0.0.7", "::1"],
        );
        pki
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write_leaf(&self, dns: &[&str], ips: &[&str]) {
        let key = KeyPair::generate().unwrap();
        let mut params =
            CertificateParams::new(dns.iter().map(|d| (*d).to_owned()).collect::<Vec<_>>())
                .unwrap();
        for ip in ips {
            params
                .subject_alt_names
                .push(SanType::IpAddress(ip.parse().unwrap()));
        }
        let cert = params.signed_by(&key, &self.ca).unwrap();
        std::fs::write(self.path("tls.crt"), cert.pem()).unwrap();
        std::fs::write(self.path("tls.key"), key.serialize_pem()).unwrap();
    }

    fn bundle(&self, identity: bool, ca: bool) -> Arc<TlsBundle> {
        let spec = TlsBundleSpec::new(
            identity.then(|| self.path("tls.crt")),
            identity.then(|| self.path("tls.key")),
            ca.then(|| self.path("ca.crt")),
        );
        TlsBundle::load_with(
            "internal",
            spec,
            Arc::new(crate::tls::configured_provider()),
            SystemTime::now(),
        )
        .unwrap()
    }
}

#[test]
fn a_listener_needs_an_identity() {
    let pki = Pki::new();
    let err =
        ServerTls::with_bundle_provider(pki.bundle(false, true), ClientAuth::None, Vec::new())
            .unwrap_err();
    assert!(matches!(err, ServerTlsError::NoIdentity { .. }), "{err}");
}

#[test]
fn client_auth_needs_a_ca() {
    let pki = Pki::new();
    for mode in [ClientAuth::Optional, ClientAuth::Required] {
        let err =
            ServerTls::with_bundle_provider(pki.bundle(true, false), mode, Vec::new()).unwrap_err();
        assert!(matches!(err, ServerTlsError::NoCa { .. }), "{err}");
        assert!(
            err.to_string().contains(&format!("client_auth: {mode}")),
            "{err}"
        );
    }
    ServerTls::with_bundle_provider(pki.bundle(true, false), ClientAuth::None, Vec::new()).unwrap();
}

#[test]
fn builds_every_client_auth_mode_with_alpn() {
    let pki = Pki::new();
    for mode in [ClientAuth::None, ClientAuth::Optional, ClientAuth::Required] {
        let tls = ServerTls::with_bundle_provider(
            pki.bundle(true, true),
            mode,
            vec![b"http/1.1".to_vec()],
        )
        .unwrap();
        assert_eq!(tls.client_auth(), mode);
        assert_eq!(tls.config().alpn_protocols, vec![b"http/1.1".to_vec()]);
    }
}

#[test]
fn follows_the_bundle_generation() {
    let pki = Pki::new();
    let bundle = pki.bundle(true, true);
    let tls =
        ServerTls::with_bundle_provider(Arc::clone(&bundle), ClientAuth::Required, Vec::new())
            .unwrap();
    let before = tls.config();
    assert!(
        Arc::ptr_eq(&before, &tls.config()),
        "same generation, same config"
    );

    pki.write_leaf(&["rotated.gears.svc"], &[]);
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Reloaded { generation: 2 }
    ));
    let after = tls.config();
    assert!(
        !Arc::ptr_eq(&before, &after),
        "a new generation builds a new config"
    );
    assert!(bundle.current().leaf_matches_host("rotated.gears.svc"));
}

#[test]
fn leaf_matches_host_like_a_client() {
    let pki = Pki::new();
    let material = pki.bundle(true, true).current();
    assert!(material.leaf_matches_host("worker.gears.svc"));
    assert!(material.leaf_matches_host("orders-0.workers.gears.svc"));
    assert!(material.leaf_matches_host("10.0.0.7"));
    assert!(material.leaf_matches_host("[::1]"));
    assert!(material.leaf_matches_host("::1"));
    assert!(!material.leaf_matches_host("a.b.workers.gears.svc"));
    assert!(!material.leaf_matches_host("other.gears.svc"));
    assert!(!material.leaf_matches_host("10.0.0.8"));
    assert!(!material.leaf_matches_host(""));
    assert!(
        !pki.bundle(false, true)
            .current()
            .leaf_matches_host("worker.gears.svc")
    );
}

#[test]
fn client_auth_parses_lowercase() {
    let parsed: ListenerTlsConfig =
        serde_json::from_str(r#"{"bundle":"internal","client_auth":"optional"}"#).unwrap();
    assert_eq!(parsed.client_auth, ClientAuth::Optional);
    let default: ListenerTlsConfig = serde_json::from_str(r#"{"bundle":"internal"}"#).unwrap();
    assert_eq!(default.client_auth, ClientAuth::None);
    assert!(serde_json::from_str::<ListenerTlsConfig>(r#"{"bundle":"x","extra":1}"#).is_err());
    assert!(
        serde_json::from_str::<ListenerTlsConfig>(r#"{"bundle":"x","client_auth":"want"}"#)
            .is_err()
    );
}

#[test]
fn a_failed_build_keeps_the_old_config_and_is_not_retried_per_handshake() {
    use std::sync::atomic::Ordering;

    let pki = Pki::new();
    let bundle = pki.bundle(true, true);
    let tls =
        ServerTls::with_bundle_provider(Arc::clone(&bundle), ClientAuth::Required, Vec::new())
            .unwrap();
    let before = tls.config();
    assert_eq!(
        tls.test_hooks.builds.load(Ordering::SeqCst),
        0,
        "built in new()"
    );

    tls.test_hooks.fail.store(true, Ordering::SeqCst);
    pki.write_leaf(&["rotated.gears.svc"], &[]);
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Reloaded { generation: 2 }
    ));
    for _ in 0..5 {
        assert!(Arc::ptr_eq(&before, &tls.config()), "the old config stays");
    }
    assert_eq!(
        tls.test_hooks.builds.load(Ordering::SeqCst),
        1,
        "built once"
    );
    assert_eq!(bundle.reload_failures(), 1, "counted once");

    // The failed generation is not retried; the next reload is.
    tls.test_hooks.fail.store(false, Ordering::SeqCst);
    assert!(Arc::ptr_eq(&before, &tls.config()));
    pki.write_leaf(&["again.gears.svc"], &[]);
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Reloaded { generation: 3 }
    ));
    let after = tls.config();
    assert!(!Arc::ptr_eq(&before, &after));
    assert!(
        Arc::ptr_eq(&after, &tls.config()),
        "built once per generation"
    );
    assert_eq!(tls.test_hooks.builds.load(Ordering::SeqCst), 2);
}

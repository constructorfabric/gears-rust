//! The broker URLs each [`RestTls`] policy refuses before a request is sent,
//! and the policies a [`RestBroker`](crate::rest::RestBroker) builds with.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use toolkit_security::tls::TlsBundleSpec;

use super::*;
use crate::rest::RestBroker;

/// A CA, a leaf it signed and the PEM files of both, kept while the tests
/// load bundles from them.
struct Fixture {
    _dir: tempfile::TempDir,
    ca: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
}

fn fixture() -> Fixture {
    // Already installed is fine; FIPS builds refuse to build a TLS config
    // without one.
    drop(toolkit_security::tls::configured_provider().install_default());
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().expect("CA key"))
        .expect("self-signed CA");
    let key = KeyPair::generate().expect("leaf key");
    let leaf = CertificateParams::new(vec!["reports".to_owned()])
        .expect("leaf params")
        .signed_by(&key, &ca)
        .expect("leaf signed by the CA");
    let dir = tempfile::tempdir().expect("temp dir");
    let write = |name: &str, content: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, content).expect("write a PEM file");
        path
    };
    Fixture {
        ca: write("ca.crt", &ca.pem()),
        certificate: write("tls.crt", &leaf.pem()),
        private_key: write("tls.key", &key.serialize_pem()),
        _dir: dir,
    }
}

impl Fixture {
    /// A bundle with the CA as its trust set, and the leaf as its identity
    /// when `identity`.
    fn bundle(&self, name: &str, identity: bool) -> Arc<TlsBundle> {
        let (certificate, private_key) = if identity {
            (
                Some(self.certificate.clone()),
                Some(self.private_key.clone()),
            )
        } else {
            (None, None)
        };
        TlsBundle::load(
            name,
            TlsBundleSpec::new(certificate, private_key, Some(self.ca.clone())),
        )
        .expect("the bundle loads")
    }

    /// Process settings in `mode` whose default client bundle is `bundle`.
    fn process(&self, mode: BetweenProcesses, bundle: Arc<TlsBundle>) -> ClientTlsContext {
        let mut bundles = BTreeMap::new();
        bundles.insert(bundle.name().to_owned(), bundle);
        ClientTlsContext::new(mode, bundles, Some("internal")).expect("the default bundle exists")
    }
}

/// Process settings in `mode` with no bundle at all.
fn bare(mode: BetweenProcesses) -> ClientTlsContext {
    ClientTlsContext::new(mode, BTreeMap::new(), None).expect("no default bundle to resolve")
}

/// Whether `toolkit-http` defaults to TLS only (its `fips` feature). Then an
/// unset `require_tls` keeps `native` on TLS at loopback too, and `none`
/// refuses plaintext everywhere.
fn fips_default() -> bool {
    TransportSecurity::default() == TransportSecurity::TlsOnly
}

fn refusal(tls: &RestTls, url: &str) -> String {
    match tls.check_endpoint(url) {
        Ok(()) => panic!("{url} must be refused under {tls:?}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn the_default_policy_refuses_nothing_up_front() {
    for url in ["http://10.0.0.1:8080", "https://broker.example", "ftp://x"] {
        assert!(RestTls::default().check_endpoint(url).is_ok(), "{url}");
    }
}

#[test]
fn native_allows_plaintext_only_to_a_loopback_ip_literal_and_not_in_fips() {
    let f = fixture();
    let tls = RestTls::process(f.process(BetweenProcesses::Native, f.bundle("internal", false)));
    for url in [
        "http://10.0.0.1:8080",
        "http://localhost:8080",
        "http://event-broker.gears.svc:8080",
    ] {
        let err = refusal(&tls, url);
        assert!(err.contains("native"), "{url}: {err}");
    }
    for url in ["http://127.0.0.1:8080", "http://[::1]:8080"] {
        if fips_default() {
            let err = refusal(&tls, url);
            assert!(
                err.contains("native") && err.contains("loopback included"),
                "{url}: {err}"
            );
        } else {
            assert!(tls.check_endpoint(url).is_ok(), "{url}");
        }
    }
    assert!(
        tls.check_endpoint("https://event-broker.gears.svc:8443")
            .is_ok()
    );
}

#[test]
fn native_needs_a_client_bundle_with_a_ca() {
    let tls = RestTls::process(bare(BetweenProcesses::Native));
    let err = refusal(&tls, "https://event-broker.gears.svc:8443");
    assert!(err.contains("needs a client bundle"), "{err}");
    let err = refusal(&tls, "http://127.0.0.1:8080");
    if fips_default() {
        // No loopback exemption: the scheme is refused first.
        assert!(err.contains("over https"), "{err}");
    } else {
        // The loopback exemption does not lift the bundle requirement.
        assert!(err.contains("needs a client bundle"), "{err}");
    }
}

#[test]
fn none_follows_the_build_default_for_plaintext() {
    let tls = RestTls::process(bare(BetweenProcesses::None));
    for url in ["http://127.0.0.1:8080", "http://10.0.0.1:8080"] {
        if fips_default() {
            let err = refusal(&tls, url);
            assert!(err.contains("FIPS build"), "{url}: {err}");
        } else {
            assert!(tls.check_endpoint(url).is_ok(), "{url}");
        }
    }
    assert!(tls.check_endpoint("https://broker.example:8443").is_ok());
}

#[test]
fn the_secure_profile_needs_a_client_identity_under_native() {
    let f = fixture();
    let trust_only = f.process(BetweenProcesses::Native, f.bundle("internal", false));
    let tls = RestTls::process(trust_only.with_secure_profile(true));
    let err = refusal(&tls, "https://event-broker.gears.svc:8443");
    assert!(err.contains("no `certificate`"), "{err}");

    let with_identity = f.process(BetweenProcesses::Native, f.bundle("internal", true));
    let tls = RestTls::process(with_identity.with_secure_profile(true));
    assert!(
        tls.check_endpoint("https://event-broker.gears.svc:8443")
            .is_ok()
    );
}

#[test]
fn mesh_allows_plaintext_to_the_local_proxy_and_beyond() {
    let tls = RestTls::process(bare(BetweenProcesses::Mesh));
    for url in ["http://event-broker.gears.svc:8080", "http://10.0.0.1:8080"] {
        assert!(tls.check_endpoint(url).is_ok(), "{url}");
    }
}

#[test]
fn the_secure_profile_with_none_allows_only_loopback_ip_literals() {
    let tls = RestTls::process(bare(BetweenProcesses::None).with_secure_profile(true));
    for url in [
        "https://event-broker.gears.svc:8443",
        "https://localhost:8443",
        "http://10.0.0.1:8080",
    ] {
        let err = refusal(&tls, url);
        assert!(err.contains("loopback IP literal"), "{url}: {err}");
    }
    assert!(tls.check_endpoint("https://127.0.0.1:8443").is_ok());
}

#[test]
fn a_bundle_policy_is_https_only() {
    let f = fixture();
    let tls = RestTls::bundle(f.bundle("eventctl", true));
    for url in ["http://127.0.0.1:8080", "http://10.0.0.1:8080"] {
        let err = refusal(&tls, url);
        assert!(err.contains("over https"), "{url}: {err}");
    }
    assert!(tls.check_endpoint("https://broker.example:8443").is_ok());
}

#[test]
fn every_policy_refuses_a_scheme_other_than_http_or_https() {
    let f = fixture();
    let policies = [
        RestTls::process(bare(BetweenProcesses::Mesh)),
        RestTls::bundle(f.bundle("eventctl", false)),
    ];
    for tls in &policies {
        let err = refusal(tls, "unix:///var/run/broker.sock");
        assert!(err.contains("neither http nor https"), "{tls:?}: {err}");
    }
}

#[test]
fn a_refusal_never_quotes_the_url() {
    let tls = RestTls::process(bare(BetweenProcesses::Native));
    let err = refusal(&tls, "http://user:planted-secret@10.0.0.1:8080/");
    assert!(!err.contains("planted-secret"), "{err}");
    assert!(!err.contains("10.0.0.1"), "{err}");
}

#[test]
fn the_debug_form_names_no_file_and_no_key() {
    let f = fixture();
    let rendered = format!("{:?}", RestTls::bundle(f.bundle("eventctl", true)));
    assert_eq!(rendered, r#"RestTls::Bundle("eventctl")"#);
}

#[tokio::test]
async fn with_tls_refuses_before_any_request_and_new_stays_permissive() {
    // Standalone construction keeps its behavior: no policy, no up-front check.
    let standalone = RestBroker::new("http://10.0.0.1:8080");
    assert!(standalone.is_ok());

    // Refused by the scheme rule, in a FIPS build or not, before the missing
    // bundle is reported.
    let refused = RestBroker::new("http://10.0.0.1:8080")
        .and_then(|broker| broker.with_tls(RestTls::process(bare(BetweenProcesses::Native))));
    let Err(err) = refused else {
        panic!("plaintext to a remote host must be refused under native");
    };
    assert!(
        matches!(err, EventBrokerError::Transport(ref reason) if reason.contains("native")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_process_policy_shares_the_process_bundle() {
    let f = fixture();
    // Trust only: a FIPS build may refuse to build a client-auth config
    // (toolkit-http fails closed), and sharing does not depend on an identity.
    let bundle = f.bundle("internal", false);
    let tls = RestTls::process(f.process(BetweenProcesses::Native, Arc::clone(&bundle)));
    // Before the client: this handle, the settings' map and their default.
    let held_by_settings = 3;
    assert_eq!(Arc::strong_count(&bundle), held_by_settings);
    let broker = RestBroker::new("https://event-broker.gears.svc:8443")
        .and_then(|broker| broker.with_tls(tls))
        .and_then(|broker| broker.with_sync_wait(std::time::Duration::from_secs(5)))
        .expect("native with a bundle accepts an https broker");
    // The rebuilt client holds the process's bundle itself, not a copy, so a
    // reloaded certificate or trust set reaches its next connection.
    assert!(Arc::strong_count(&bundle) > held_by_settings);
    drop(broker);
}

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, date_time_ymd,
};

use super::*;

/// A test CA.
struct Ca {
    issuer: CertifiedIssuer<'static, KeyPair>,
}

impl Ca {
    fn new(name: &str) -> Self {
        Self {
            issuer: CertifiedIssuer::self_signed(ca_params(name), KeyPair::generate().unwrap())
                .unwrap(),
        }
    }

    /// An intermediate CA issued by this one.
    fn intermediate(&self, name: &str) -> Self {
        Self {
            issuer: CertifiedIssuer::signed_by(
                ca_params(name),
                KeyPair::generate().unwrap(),
                &self.issuer,
            )
            .unwrap(),
        }
    }

    fn pem(&self) -> String {
        self.issuer.pem()
    }

    /// A leaf for `localhost`; `params` adjusts it before signing.
    fn leaf_with(&self, adjust: impl FnOnce(&mut CertificateParams)) -> Leaf {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        adjust(&mut params);
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        Leaf {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        }
    }

    fn leaf(&self) -> Leaf {
        self.leaf_with(|_| {})
    }
}

fn ca_params(name: &str) -> CertificateParams {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, format!("{name} test CA"));
    params
}

struct Leaf {
    cert_pem: String,
    key_pem: String,
}

/// Bundle files in a temporary directory.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// Write `leaf` and `ca`; returns the spec for them.
    fn bundle(&self, leaf: &Leaf, ca: &str) -> TlsBundleSpec {
        TlsBundleSpec::new(
            Some(self.write("tls.crt", &leaf.cert_pem)),
            Some(self.write("tls.key", &leaf.key_pem)),
            Some(self.write("ca.crt", ca)),
        )
    }
}

fn load(spec: TlsBundleSpec) -> Result<Arc<TlsBundle>, TlsBundleError> {
    TlsBundle::load("internal", spec)
}

fn err_text(result: Result<Arc<TlsBundle>, TlsBundleError>) -> String {
    result.expect_err("must be refused").to_string()
}

fn leaf_der(material: &TlsMaterial) -> Vec<u8> {
    material.identity().unwrap().cert[0].to_vec()
}

#[test]
fn loads_identity_and_trust() {
    let ca = Ca::new("a");
    let files = Files::new();
    let bundle = load(files.bundle(&ca.leaf(), &ca.pem())).unwrap();
    let material = bundle.current();
    assert_eq!(material.generation(), 1);
    assert!(material.identity().is_some());
    assert_eq!(material.trust().unwrap().len(), 1);
    assert_eq!(material.trust_certificates().len(), 1);
    assert!(material.leaf_not_after().is_some());
    assert!(bundle.has_ca() && bundle.has_identity());
}

#[test]
fn loads_a_trust_only_bundle() {
    let ca = Ca::new("a");
    let files = Files::new();
    let spec = TlsBundleSpec::new(None, None, Some(files.write("ca.crt", &ca.pem())));
    let bundle = load(spec).unwrap();
    assert!(bundle.current().identity().is_none());
    assert!(!bundle.has_identity());
}

#[test]
fn loads_a_chain_with_an_intermediate() {
    let root = Ca::new("root");
    let intermediate = root.intermediate("intermediate");
    let leaf = intermediate.leaf();
    let files = Files::new();
    let chain = format!("{}{}", leaf.cert_pem, intermediate.pem());
    let spec = TlsBundleSpec::new(
        Some(files.write("tls.crt", &chain)),
        Some(files.write("tls.key", &leaf.key_pem)),
        Some(files.write("ca.crt", &root.pem())),
    );
    let bundle = load(spec).unwrap();
    assert_eq!(bundle.current().identity().unwrap().cert.len(), 2);
}

#[test]
fn refuses_a_chain_out_of_order() {
    let root = Ca::new("root");
    let intermediate = root.intermediate("intermediate");
    let leaf = intermediate.leaf();
    let files = Files::new();
    let chain = format!("{}{}", intermediate.pem(), leaf.cert_pem);
    let spec = TlsBundleSpec::new(
        Some(files.write("tls.crt", &chain)),
        Some(files.write("tls.key", &leaf.key_pem)),
        None,
    );
    let text = err_text(load(spec));
    assert!(text.contains("tls.bundles.internal.certificate"), "{text}");
    assert!(text.contains("out of order"), "{text}");
}

#[test]
fn refuses_a_chain_with_an_unrelated_issuer() {
    let leaf = Ca::new("a").leaf();
    let other = Ca::new("other");
    let files = Files::new();
    let chain = format!("{}{}", leaf.cert_pem, other.pem());
    let spec = TlsBundleSpec::new(
        Some(files.write("tls.crt", &chain)),
        Some(files.write("tls.key", &leaf.key_pem)),
        None,
    );
    assert!(err_text(load(spec)).contains("out of order"));
}

#[test]
fn refuses_an_expired_leaf() {
    let ca = Ca::new("a");
    let leaf = ca.leaf_with(|p| {
        p.not_before = date_time_ymd(2020, 1, 1);
        p.not_after = date_time_ymd(2021, 1, 1);
    });
    let files = Files::new();
    let text = err_text(load(files.bundle(&leaf, &ca.pem())));
    assert!(text.contains("has expired"), "{text}");
    assert!(
        text.contains("tls.crt"),
        "the message names the file: {text}"
    );
}

#[test]
fn refuses_a_leaf_not_valid_yet() {
    let ca = Ca::new("a");
    let leaf = ca.leaf_with(|p| {
        p.not_before = date_time_ymd(2100, 1, 1);
        p.not_after = date_time_ymd(2101, 1, 1);
    });
    let files = Files::new();
    assert!(err_text(load(files.bundle(&leaf, &ca.pem()))).contains("not valid yet"));
}

#[test]
fn refuses_a_key_that_does_not_match() {
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let other = ca.leaf();
    let files = Files::new();
    let spec = TlsBundleSpec::new(
        Some(files.write("tls.crt", &leaf.cert_pem)),
        Some(files.write("tls.key", &other.key_pem)),
        None,
    );
    let text = err_text(load(spec));
    assert!(text.contains("tls.bundles.internal.private_key"), "{text}");
    assert!(text.contains("does not match"), "{text}");
}

#[test]
fn refuses_a_key_that_is_not_pem_without_echoing_it() {
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let files = Files::new();
    let spec = TlsBundleSpec::new(
        Some(files.write("tls.crt", &leaf.cert_pem)),
        Some(files.write("tls.key", "SECRET-NOT-A-KEY")),
        None,
    );
    let text = err_text(load(spec));
    assert!(text.contains("not a PEM private key"), "{text}");
    assert!(!text.contains("SECRET"), "{text}");
}

#[test]
fn refuses_empty_and_unreadable_files() {
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let files = Files::new();
    let spec = TlsBundleSpec::new(
        Some(files.write("tls.crt", "")),
        Some(files.write("tls.key", &leaf.key_pem)),
        None,
    );
    assert!(err_text(load(spec)).contains("contains no PEM certificate"));

    let missing = files.path("missing.crt");
    let spec = TlsBundleSpec::new(None, None, Some(missing.clone()));
    let err = load(spec).expect_err("unreadable");
    assert!(matches!(&err, TlsBundleError::Read { setting: "ca", path, .. } if *path == missing));

    let spec = TlsBundleSpec::new(None, None, Some(files.write("ca.crt", "garbage")));
    assert!(err_text(load(spec)).contains("tls.bundles.internal.ca"));
}

#[test]
fn refuses_inconsistent_settings() {
    let files = Files::new();
    let cert = files.write("tls.crt", "x");
    let text = err_text(load(TlsBundleSpec::new(Some(cert), None, None)));
    assert!(text.contains("without `private_key`"), "{text}");
    let text = err_text(load(TlsBundleSpec::new(None, None, None)));
    assert!(text.contains("neither"), "{text}");
}

#[test]
fn proof_of_possession_tells_matching_keys_apart() {
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let other = ca.leaf();
    let provider = crate::tls::tls_provider();
    let chain = parse_certificates(leaf.cert_pem.as_bytes()).unwrap();
    let fields = x509::parse(&chain[0]).unwrap();
    let load_key = |pem: &str| {
        provider
            .key_provider
            .load_private_key(PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap())
            .unwrap()
    };
    assert!(proves_possession(load_key(&leaf.key_pem).as_ref(), &fields, &provider).is_ok());
    let err = proves_possession(load_key(&other.key_pem).as_ref(), &fields, &provider).unwrap_err();
    assert!(err.contains("does not match"), "{err}");
}

#[test]
fn reload_swaps_identity_and_trust_together() {
    let ca_a = Ca::new("a");
    let ca_b = Ca::new("b");
    let files = Files::new();
    let bundle = load(files.bundle(&ca_a.leaf(), &ca_a.pem())).unwrap();
    let before = bundle.current();
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Unchanged
    ));

    files.bundle(&ca_b.leaf(), &ca_b.pem());
    let outcome = bundle.reload_if_changed(SystemTime::now());
    assert!(
        matches!(outcome, ReloadOutcome::Reloaded { generation: 2 }),
        "{outcome:?}"
    );
    let after = bundle.current();
    assert_ne!(leaf_der(&before), leaf_der(&after));
    assert_ne!(before.trust_certificates(), after.trust_certificates());
    // The snapshot taken before the reload is untouched.
    assert_eq!(before.generation(), 1);
    assert_eq!(bundle.reload_failures(), 0);
}

#[test]
fn failed_reload_keeps_the_previous_material_and_counts_once() {
    let ca = Ca::new("a");
    let files = Files::new();
    let bundle = load(files.bundle(&ca.leaf(), &ca.pem())).unwrap();
    let before = leaf_der(&bundle.current());

    // A rotation written one file at a time: the new certificate first.
    let next = ca.leaf();
    files.write("tls.crt", &next.cert_pem);
    let outcome = bundle.reload_if_changed(SystemTime::now());
    assert!(matches!(outcome, ReloadOutcome::Failed(_)), "{outcome:?}");
    assert_eq!(leaf_der(&bundle.current()), before);
    assert_eq!(bundle.current().generation(), 1);
    assert_eq!(bundle.reload_failures(), 1);

    // The same broken content is validated again but not counted again.
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Failed(_)
    ));
    assert_eq!(bundle.reload_failures(), 1);

    // The key arrives: the next tick picks the rotation up.
    files.write("tls.key", &next.key_pem);
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Reloaded { generation: 2 }
    ));
    assert_eq!(
        leaf_der(&bundle.current()),
        parse_certificates(next.cert_pem.as_bytes()).unwrap()[0].to_vec()
    );
}

#[test]
fn failed_reload_of_a_removed_file_keeps_serving() {
    let ca = Ca::new("a");
    let files = Files::new();
    let spec = files.bundle(&ca.leaf(), &ca.pem());
    let bundle = load(spec).unwrap();
    std::fs::remove_file(files.path("ca.crt")).unwrap();
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Failed(TlsBundleError::Read { .. })
    ));
    assert!(bundle.current().trust().is_some());
    assert_eq!(bundle.reload_failures(), 1);
    // A file that stays missing is counted once.
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Failed(TlsBundleError::Read { .. })
    ));
    assert_eq!(bundle.reload_failures(), 1);
    // Once it is back (unchanged), a new failure counts again.
    files.write("ca.crt", &ca.pem());
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Unchanged
    ));
    std::fs::remove_file(files.path("ca.crt")).unwrap();
    bundle.reload_if_changed(SystemTime::now());
    assert_eq!(bundle.reload_failures(), 2);
}

/// A renewal staged before its `notBefore` (or seen under clock skew) fails
/// while it is not valid yet, and is picked up by the first poll after it
/// becomes valid, although the file content never changes.
#[test]
fn a_renewal_that_is_not_valid_yet_is_picked_up_once_valid() {
    let ca = Ca::new("a");
    let files = Files::new();
    let bundle = load(files.bundle(&ca.leaf(), &ca.pem())).unwrap();
    let renewal = ca.leaf_with(|p| {
        p.not_before = date_time_ymd(2090, 1, 1);
        p.not_after = date_time_ymd(2100, 1, 1);
    });
    files.bundle(&renewal, &ca.pem());
    let before_valid = SystemTime::UNIX_EPOCH + Duration::from_hours(119 * 365 * 24);
    let outcome = bundle.reload_if_changed(before_valid);
    assert!(
        matches!(&outcome, ReloadOutcome::Failed(e) if e.to_string().contains("not valid yet")),
        "{outcome:?}"
    );
    assert!(matches!(
        bundle.reload_if_changed(before_valid),
        ReloadOutcome::Failed(_)
    ));
    assert_eq!(bundle.reload_failures(), 1);
    assert_eq!(bundle.current().generation(), 1);

    let once_valid = SystemTime::UNIX_EPOCH + Duration::from_hours(121 * 365 * 24);
    assert!(matches!(
        bundle.reload_if_changed(once_valid),
        ReloadOutcome::Reloaded { generation: 2 }
    ));
    assert_eq!(
        leaf_der(&bundle.current()),
        parse_certificates(renewal.cert_pem.as_bytes()).unwrap()[0].to_vec()
    );
}

#[test]
fn a_consumer_failure_is_counted() {
    let ca = Ca::new("a");
    let files = Files::new();
    let bundle = load(files.bundle(&ca.leaf(), &ca.pem())).unwrap();
    bundle.record_failure();
    assert_eq!(bundle.reload_failures(), 1);
}

#[test]
fn reload_refuses_material_that_expired_meanwhile() {
    let ca = Ca::new("a");
    let files = Files::new();
    let bundle = load(files.bundle(&ca.leaf(), &ca.pem())).unwrap();
    files.bundle(
        &ca.leaf_with(|p| p.not_after = date_time_ymd(2100, 1, 1)),
        &ca.pem(),
    );
    let far_future = SystemTime::UNIX_EPOCH + Duration::from_hours(131 * 365 * 24);
    assert!(matches!(
        bundle.reload_if_changed(far_future),
        ReloadOutcome::Failed(TlsBundleError::Invalid {
            setting: "certificate",
            ..
        })
    ));
}

#[cfg(feature = "tls-reload")]
#[tokio::test(flavor = "multi_thread")]
async fn watch_polls_until_shutdown() {
    let ca = Ca::new("a");
    let files = Files::new();
    let spec = files
        .bundle(&ca.leaf(), &ca.pem())
        .with_reload_interval(Duration::from_millis(20));
    let bundle = load(spec).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(Arc::clone(&bundle).watch(async {
        drop(stopped.await);
    }));
    files.bundle(&ca.leaf(), &ca.pem());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while bundle.current().generation() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "reload not seen");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

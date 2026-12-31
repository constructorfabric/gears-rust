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
    // A FIPS build refuses to load a bundle without an installed provider;
    // already installed is fine.
    #[cfg(feature = "fips")]
    drop(crate::tls::configured_provider().install_default());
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

/// `certificate` or `ca` pointed at a key file whose line breaks were lost:
/// the PEM parser repeats that line in its error, the bundle's error and the
/// reload log must not, neither as text nor as a byte list.
#[test]
fn a_pem_error_never_repeats_the_file() {
    const SECRET: &str = "c2VjcmV0LWtleS1ieXRlcw";
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let secret_bytes = format!("{:?}", SECRET.as_bytes());
    let secret_bytes = secret_bytes.trim_matches(['[', ']']);
    let assert_clean = |text: &str| {
        assert!(!text.contains(SECRET), "{text}");
        assert!(!text.contains(secret_bytes), "{text}");
    };
    for pem in [
        format!("-----BEGIN PRIVATE KEY-----{SECRET}-----END PRIVATE KEY-----"),
        format!("-----BEGIN {SECRET}-----\nAAAA\n"),
    ] {
        let files = Files::new();
        let mut as_certificate = files.bundle(&leaf, &ca.pem());
        as_certificate.certificate = Some(files.write("mangled.pem", &pem));
        let as_ca = TlsBundleSpec::new(None, None, Some(files.path("mangled.pem")));
        for spec in [as_certificate, as_ca] {
            let err = load(spec).expect_err("not a certificate");
            assert!(err.to_string().contains("invalid PEM"), "{err}");
            assert_clean(&err.to_string());
            assert_clean(&format!("{err:?}"));
        }

        let bundle = load(files.bundle(&leaf, &ca.pem())).unwrap();
        files.write("ca.crt", &pem);
        let (outcome, log, _) = with_logs(|| bundle.reload_if_changed(SystemTime::now()));
        assert!(matches!(outcome, ReloadOutcome::Failed(_)), "{outcome:?}");
        assert!(log.contains("invalid PEM"), "{log}");
        assert_clean(&log);
    }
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
    let provider = crate::tls::configured_provider();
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

/// Formatted JSON log records, read back by the rotation-log tests.
#[derive(Clone, Default)]
struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Keeps a second dispatcher registered for the whole binary. With only one,
/// tracing-core computes a callsite's interest from the registering thread's
/// default, so a test without a capture can cache `never` for a callsite
/// another test's capture needs (`cargo test` runs them in one process).
fn keep_interest_shared() {
    static SHARED: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SHARED.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}

/// Run `f` with a JSON subscriber on this thread; returns its result, the
/// raw log text and the `fields` of every `TLS bundle …` record.
fn with_logs<T>(f: impl FnOnce() -> T) -> (T, String, Vec<serde_json::Value>) {
    keep_interest_shared();
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(buffer.clone())
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let events = text
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| {
            record["fields"]["message"]
                .as_str()
                .is_some_and(|m| m == "TLS bundle loaded" || m == "TLS bundle reloaded")
        })
        .map(|record| {
            assert_eq!(record["level"], "INFO", "{record}");
            record["fields"].clone()
        })
        .collect();
    (out, text, events)
}

/// SHA-256 of a PEM certificate's DER, computed independently of the bundle.
fn fp(pem: &str) -> String {
    let der = parse_certificates(pem.as_bytes()).unwrap();
    hex::encode(aws_lc_rs::digest::digest(
        &aws_lc_rs::digest::SHA256,
        &der[0],
    ))
}

fn sorted_join(mut fps: Vec<String>) -> String {
    fps.sort();
    fps.join(",")
}

fn assert_event(
    event: &serde_json::Value,
    message: &str,
    generation: u64,
    leaf: &str,
    trust: &str,
) {
    assert_eq!(event["message"], message, "{event}");
    assert_eq!(event["bundle"], "internal", "{event}");
    assert_eq!(event["generation"].as_u64(), Some(generation), "{event}");
    assert_eq!(event["leaf_sha256"], leaf, "{event}");
    assert_eq!(event["trust_ca_sha256"], trust, "{event}");
}

/// No private key or PEM text reaches the log.
fn assert_no_secrets(text: &str, keys: &[&Leaf]) {
    assert!(!text.contains("-----BEGIN"), "{text}");
    assert!(!text.contains("PRIVATE KEY"), "{text}");
    for leaf in keys {
        let body = leaf.key_pem.lines().nth(1).unwrap();
        assert!(!text.contains(body), "key material in the log: {text}");
    }
}

/// The initial load logs the bundle name, generation 1, the leaf and the
/// trusted CA fingerprints; the same values are on the published material.
#[test]
fn initial_load_logs_the_published_fingerprints() {
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let files = Files::new();
    let spec = files.bundle(&leaf, &ca.pem());
    let (bundle, text, events) = with_logs(|| load(spec).unwrap());
    assert_eq!(events.len(), 1, "{text}");
    assert_event(
        &events[0],
        "TLS bundle loaded",
        1,
        &fp(&leaf.cert_pem),
        &fp(&ca.pem()),
    );
    let published = bundle.current().fingerprints().unwrap();
    assert_eq!(published.leaf.as_deref(), Some(fp(&leaf.cert_pem).as_str()));
    assert_eq!(published.trust, vec![fp(&ca.pem())]);
    assert_no_secrets(&text, &[&leaf]);
}

#[test]
fn a_trust_only_bundle_logs_no_leaf() {
    let ca_a = Ca::new("a");
    let ca_b = Ca::new("b");
    let files = Files::new();
    let trust = format!("{}{}", ca_a.pem(), ca_b.pem());
    let spec = TlsBundleSpec::new(None, None, Some(files.write("ca.crt", &trust)));
    let (_bundle, text, events) = with_logs(|| load(spec).unwrap());
    assert_eq!(events.len(), 1, "{text}");
    assert_event(
        &events[0],
        "TLS bundle loaded",
        1,
        "none",
        &sorted_join(vec![fp(&ca_a.pem()), fp(&ca_b.pem())]),
    );
}

/// A leaf-only renewal changes the leaf fingerprint and the generation;
/// the logged CA set stays the same (ADR-0013 "Confirmation").
#[test]
fn leaf_only_reload_keeps_the_logged_ca_set() {
    let ca = Ca::new("a");
    let first = ca.leaf();
    let files = Files::new();
    let bundle = load(files.bundle(&first, &ca.pem())).unwrap();
    let renewed = ca.leaf();
    files.bundle(&renewed, &ca.pem());
    let (outcome, text, events) = with_logs(|| bundle.reload_if_changed(SystemTime::now()));
    assert!(matches!(outcome, ReloadOutcome::Reloaded { generation: 2 }));
    assert_eq!(events.len(), 1, "{text}");
    assert_event(
        &events[0],
        "TLS bundle reloaded",
        2,
        &fp(&renewed.cert_pem),
        &fp(&ca.pem()),
    );
    assert_ne!(fp(&first.cert_pem), fp(&renewed.cert_pem));
    assert_no_secrets(&text, &[&first, &renewed]);
}

/// The three CA rotation phases: each successful reload logs the exact
/// generation published, its leaf and the sorted trust set.
#[test]
fn ca_rotation_logs_each_trust_set() {
    let old = Ca::new("old");
    let new = Ca::new("new");
    let old_leaf = old.leaf();
    let files = Files::new();
    let bundle = load(files.bundle(&old_leaf, &old.pem())).unwrap();
    let both = sorted_join(vec![fp(&old.pem()), fp(&new.pem())]);

    // Phase 1: trust both CAs, the leaf stays.
    files.write("ca.crt", &format!("{}{}", new.pem(), old.pem()));
    let (_, text, events) = with_logs(|| bundle.reload_if_changed(SystemTime::now()));
    assert_eq!(events.len(), 1, "{text}");
    assert_event(
        &events[0],
        "TLS bundle reloaded",
        2,
        &fp(&old_leaf.cert_pem),
        &both,
    );

    // Phase 2: roll the leaf to the new CA, both CAs still trusted.
    let new_leaf = new.leaf();
    files.write("tls.crt", &new_leaf.cert_pem);
    files.write("tls.key", &new_leaf.key_pem);
    let (_, text, events) = with_logs(|| bundle.reload_if_changed(SystemTime::now()));
    assert_eq!(events.len(), 1, "{text}");
    assert_event(
        &events[0],
        "TLS bundle reloaded",
        3,
        &fp(&new_leaf.cert_pem),
        &both,
    );

    // A failed reload logs no new generation and keeps the published one.
    files.write("ca.crt", "garbage");
    let (_, text, events) = with_logs(|| bundle.reload_if_changed(SystemTime::now()));
    assert!(events.is_empty(), "{text}");
    assert_eq!(bundle.current().generation(), 3);

    // Phase 3: drop the old CA.
    files.write("ca.crt", &new.pem());
    let (_, text, events) = with_logs(|| bundle.reload_if_changed(SystemTime::now()));
    assert_eq!(events.len(), 1, "{text}");
    assert_event(
        &events[0],
        "TLS bundle reloaded",
        4,
        &fp(&new_leaf.cert_pem),
        &fp(&new.pem()),
    );
    assert_eq!(
        bundle.current().fingerprints().unwrap().trust,
        vec![fp(&new.pem())]
    );
    assert_no_secrets(&text, &[&old_leaf, &new_leaf]);
}

/// Duplicate CA certificates count once and the order in `ca` does not
/// matter.
#[test]
fn trust_fingerprints_are_sorted_and_unique() {
    let ca_a = Ca::new("a");
    let ca_b = Ca::new("b");
    let files = Files::new();
    let trust = format!("{}{}{}", ca_b.pem(), ca_a.pem(), ca_b.pem());
    let spec = TlsBundleSpec::new(None, None, Some(files.write("ca.crt", &trust)));
    let bundle = load(spec).unwrap();
    let mut expected = vec![fp(&ca_a.pem()), fp(&ca_b.pem())];
    expected.sort();
    let fingerprints = bundle.current().fingerprints().unwrap();
    assert_eq!(fingerprints.trust, expected);
    assert!(fingerprints.leaf.is_none());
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

#[cfg(feature = "tls-reload")]
#[tokio::test]
async fn watch_with_a_zero_interval_returns_at_once() {
    let ca = Ca::new("a");
    let files = Files::new();
    let spec = files
        .bundle(&ca.leaf(), &ca.pem())
        .with_reload_interval(Duration::ZERO);
    let bundle = load(spec).unwrap();
    // The shutdown never completes, so only the zero interval ends the watch.
    tokio::time::timeout(
        Duration::from_secs(5),
        Arc::clone(&bundle).watch(std::future::pending()),
    )
    .await
    .expect("reloading is off");
}

/// The files are replaced between the read of the identity and the read of
/// `ca`: the first pass sees the old identity with the new `ca`, which
/// validates. It is not published and not counted as a failure; the next poll
/// publishes the new set.
#[test]
fn a_reload_does_not_publish_a_mix_of_two_rotations() {
    let ca_a = Ca::new("a");
    let ca_b = Ca::new("b");
    let old = ca_a.leaf();
    let new = ca_b.leaf();
    let files = Files::new();
    let spec = files.bundle(&old, &ca_a.pem());
    let bundle = load(spec.clone()).unwrap();

    let mut reads = 0;
    let outcome = bundle.reload_with(SystemTime::now(), || {
        reads += 1;
        if reads == 1 {
            files.bundle(&old, &ca_b.pem());
        } else {
            files.bundle(&new, &ca_b.pem());
        }
        read_files("internal", &spec)
    });
    assert!(
        matches!(outcome, ReloadOutcome::ChangedDuringRead),
        "{outcome:?}"
    );
    assert_eq!(bundle.current().generation(), 1);
    assert_eq!(bundle.reload_failures(), 0);

    let outcome = bundle.reload_if_changed(SystemTime::now());
    assert!(
        matches!(outcome, ReloadOutcome::Reloaded { generation: 2 }),
        "{outcome:?}"
    );
    assert_eq!(
        leaf_der(&bundle.current()),
        parse_certificates(new.cert_pem.as_bytes()).unwrap()[0].to_vec()
    );
}

/// Files that change during every poll are warned about on every fifth one in
/// a row; any other outcome starts the count again.
#[test]
fn files_that_never_settle_are_warned_about() {
    let ca = Ca::new("a");
    let leaf = ca.leaf();
    let files = Files::new();
    let spec = files.bundle(&leaf, &ca.pem());
    let bundle = load(spec.clone()).unwrap();
    let mut reads = 0;
    let mut unsettled = |polls: u32| {
        let ((), log, _) = with_logs(|| {
            for _ in 0..polls {
                let outcome = bundle.reload_with(SystemTime::now(), || {
                    reads += 1;
                    files.write("ca.crt", &format!("{}# {reads}\n", ca.pem()));
                    read_files("internal", &spec)
                });
                assert!(
                    matches!(outcome, ReloadOutcome::ChangedDuringRead),
                    "{outcome:?}"
                );
            }
        });
        assert_no_secrets(&log, &[&leaf]);
        log.lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|record| record["level"] == "WARN")
            .map(|record| {
                assert_eq!(record["fields"]["bundle"], "internal", "{record}");
                record["fields"]["consecutive"].as_u64().unwrap()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(unsettled(4), Vec::<u64>::new());
    assert_eq!(unsettled(6), [5, 10]);
    assert_eq!(unsettled(4), Vec::<u64>::new());

    // Each other outcome resets the count.
    files.write("ca.crt", &ca.pem());
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Unchanged
    ));
    assert_eq!(unsettled(4), Vec::<u64>::new());
    files.write("ca.crt", "garbage");
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Failed(_)
    ));
    assert_eq!(unsettled(4), Vec::<u64>::new());
    files.write("ca.crt", &format!("{}# settled\n", ca.pem()));
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Reloaded { .. }
    ));
    assert_eq!(unsettled(5), [5]);
    assert_eq!(bundle.reload_failures(), 1);
}

/// A read error of the second read is a failed reload like one of the first:
/// the previous material stays, and the next poll that meets the same error
/// does not count it again.
#[test]
fn a_file_removed_during_a_reload_is_a_failure_counted_once() {
    let ca = Ca::new("a");
    let files = Files::new();
    let spec = files.bundle(&ca.leaf(), &ca.pem());
    let bundle = load(spec.clone()).unwrap();
    files.bundle(&ca.leaf(), &ca.pem());
    let mut reads = 0;
    let outcome = bundle.reload_with(SystemTime::now(), || {
        reads += 1;
        if reads == 2 {
            std::fs::remove_file(files.path("ca.crt")).unwrap();
        }
        read_files("internal", &spec)
    });
    assert!(
        matches!(
            outcome,
            ReloadOutcome::Failed(TlsBundleError::Read { setting: "ca", .. })
        ),
        "{outcome:?}"
    );
    assert_eq!(bundle.reload_failures(), 1);
    assert_eq!(bundle.current().generation(), 1);
    assert!(matches!(
        bundle.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Failed(TlsBundleError::Read { .. })
    ));
    assert_eq!(bundle.reload_failures(), 1);
}

/// The initial load reads until two reads agree, so it never uses the first,
/// mixed one.
#[test]
fn the_initial_load_reads_until_the_files_settle() {
    let ca_a = Ca::new("a");
    let ca_b = Ca::new("b");
    let old = ca_a.leaf();
    let new = ca_b.leaf();
    let files = Files::new();
    let spec = files.bundle(&old, &ca_b.pem());
    let mut reads = 0;
    let settled = read_settled("internal", || {
        reads += 1;
        if reads == 2 {
            files.bundle(&new, &ca_b.pem());
        }
        read_files("internal", &spec)
    })
    .unwrap();
    assert_eq!(reads, 3);
    assert_eq!(
        settled.certificate.as_deref(),
        Some(new.cert_pem.as_bytes())
    );
}

/// Files that never settle stop start-up after a bounded number of reads, and
/// so does a read error.
#[test]
fn an_initial_load_of_files_that_never_settle_is_refused() {
    let ca = Ca::new("a");
    let files = Files::new();
    let spec = files.bundle(&ca.leaf(), &ca.pem());
    let mut reads = 0;
    let err = read_settled("internal", || {
        reads += 1;
        files.write("ca.crt", &format!("{}# {reads}\n", ca.pem()));
        read_files("internal", &spec)
    })
    .err()
    .expect("no consistent set");
    assert!(matches!(err, TlsBundleError::Unstable { .. }), "{err}");
    assert!(err.to_string().contains("tls.bundles.internal"), "{err}");
    assert_eq!(reads, MAX_LOAD_READS);

    std::fs::remove_file(files.path("ca.crt")).unwrap();
    assert!(matches!(
        read_settled("internal", || read_files("internal", &spec)),
        Err(TlsBundleError::Read { setting: "ca", .. })
    ));
}

/// ADR-0013 "FIPS behaviour": one start-up line per client bundle, however
/// many clients are built from it.
#[test]
fn the_client_config_is_logged_once_per_bundle() {
    let ca = Ca::new("a");
    let files = Files::new();
    let bundle = load(files.bundle(&ca.leaf(), &ca.pem())).unwrap();
    let ((), log, _) = with_logs(|| {
        bundle.log_client_config(true);
        bundle.log_client_config(true);
    });
    let records: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 1, "{log}");
    assert_eq!(records[0]["level"], "INFO", "{log}");
    assert_eq!(records[0]["fields"]["bundle"], "internal", "{log}");
    assert_eq!(records[0]["fields"]["fips"], true, "{log}");
}

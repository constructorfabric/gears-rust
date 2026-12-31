use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use hyper_util::client::legacy::connect::HttpConnector;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use toolkit_security::tls::{ReloadOutcome, TlsBundleSpec};

use super::*;

/// A self-signed certificate and its key, as the files of a bundle.
struct Files(tempfile::TempDir);

impl Files {
    fn new() -> Self {
        let files = Self(tempfile::tempdir().unwrap());
        files.rotate();
        files
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn rotate(&self) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["worker".to_owned()]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(self.path("tls.crt"), cert.pem()).unwrap();
        std::fs::write(self.path("tls.key"), key.serialize_pem()).unwrap();
    }

    fn bundle(&self, ca: bool) -> Arc<TlsBundle> {
        let spec = TlsBundleSpec::new(
            Some(self.path("tls.crt")),
            Some(self.path("tls.key")),
            ca.then(|| self.path("tls.crt")),
        );
        // A FIPS build refuses to load a bundle without an installed provider;
        // already installed is fine.
        #[cfg(feature = "fips")]
        drop(toolkit_security::tls::configured_provider().install_default());
        TlsBundle::load("internal", spec).unwrap()
    }
}

fn source(bundle: &Arc<TlsBundle>) -> BundleSource {
    let tcp = ProxyConnector::direct(HttpConnector::new(), None, None);
    // The connector in use before any reload; trust does not matter here.
    let config = bundle_config(
        &bundle.current(),
        Some(&rustls::RootCertStore::empty()),
        TlsVersion::Tls12,
    )
    .unwrap();
    BundleSource {
        bundle: Arc::clone(bundle),
        tcp: tcp.clone(),
        allow_http: false,
        min_version: TlsVersion::Tls12,
        fallback_roots: None,
        current: Mutex::new(Current {
            generation: bundle.current().generation(),
            https: https(tcp, config, false),
            failed: None,
        }),
        builds: AtomicU64::new(0),
    }
}

fn reload(files: &Files, bundle: &TlsBundle) {
    files.rotate();
    let outcome = bundle.reload_if_changed(SystemTime::now());
    assert!(
        matches!(outcome, ReloadOutcome::Reloaded { .. }),
        "{outcome:?}"
    );
}

/// A connection that took its snapshot before a reload, and gets to the
/// connector after another connection installed the new generation, does not
/// put the old one back.
#[test]
fn a_stale_snapshot_does_not_replace_a_newer_generation() {
    let files = Files::new();
    let bundle = files.bundle(true);
    let source = source(&bundle);
    reload(&files, &bundle);
    let stale = bundle.current();
    reload(&files, &bundle);

    drop(source.connector());
    assert_eq!(source.lock_current().generation, 3);
    assert_eq!(source.builds.load(Ordering::SeqCst), 1);

    drop(source.connector_for(&stale));
    assert_eq!(source.lock_current().generation, 3);
    assert_eq!(source.builds.load(Ordering::SeqCst), 1, "nothing to build");
}

/// A generation whose config cannot be built (here: neither `ca` nor fallback
/// roots) is built and counted once, not on every connection, and the next
/// reload is tried again.
#[test]
fn a_failed_generation_is_built_and_counted_once() {
    let files = Files::new();
    let bundle = files.bundle(false);
    let source = source(&bundle);
    reload(&files, &bundle);
    for _ in 0..5 {
        drop(source.connector());
    }
    assert_eq!(source.lock_current().generation, 1, "the old config stays");
    assert_eq!(source.builds.load(Ordering::SeqCst), 1);
    assert_eq!(bundle.reload_failures(), 1);

    reload(&files, &bundle);
    drop(source.connector());
    assert_eq!(source.builds.load(Ordering::SeqCst), 2);
    assert_eq!(bundle.reload_failures(), 2);
}

/// Collects formatted log lines.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// ADR-0013 "FIPS behaviour": the first client built from a bundle, REST or
/// HTTP/2, logs whether its config reports `fips()`; later ones do not.
#[test]
fn the_first_client_of_a_bundle_logs_its_fips_status() {
    let files = Files::new();
    let rest = |bundle: Arc<TlsBundle>| {
        let tcp = ProxyConnector::direct(HttpConnector::new(), None, None);
        drop(
            TlsConnector::for_bundle(
                tcp,
                bundle,
                TlsVersion::Tls12,
                None,
                TransportSecurity::TlsOnly,
            )
            .unwrap(),
        );
    };
    let h2 = |bundle: Arc<TlsBundle>| {
        drop(crate::H2TlsConnector::new(Some(bundle), None).unwrap());
    };
    let build: [&dyn Fn(Arc<TlsBundle>); 2] = [&rest, &h2];
    for client in build {
        let bundle = files.bundle(true);
        let buffer = LogBuffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            client(Arc::clone(&bundle));
            client(Arc::clone(&bundle));
        });
        let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("TLS client config built from the bundle"))
            .collect();
        assert_eq!(lines.len(), 1, "{log}");
        let fips = format!("fips={}", cfg!(feature = "fips"));
        assert!(lines[0].contains(&fips), "{log}");
        assert!(lines[0].contains("bundle=internal"), "{log}");
    }
}

//! Which crypto provider a TLS bundle is loaded with, in a process that has
//! not installed one (ADR-0013 "FIPS behaviour").
//!
//! The installed provider is process-wide and cannot be removed, so this is an
//! integration-test binary of its own with a single test.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::SystemTime;

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use toolkit_security::tls::{CryptoProvider, TlsBundle, TlsBundleSpec, configured_provider};

/// A self-signed certificate as identity and trust set.
fn bundle_files(dir: &std::path::Path) -> TlsBundleSpec {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["worker".to_owned()]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let cert = params.self_signed(&key).unwrap();
    let write = |name: &str, pem: String| {
        let path = dir.join(name);
        std::fs::write(&path, pem).unwrap();
        path
    };
    let certificate = write("tls.crt", cert.pem());
    TlsBundleSpec::new(
        Some(certificate.clone()),
        Some(write("tls.key", key.serialize_pem())),
        Some(certificate),
    )
}

#[test]
fn a_fips_build_loads_a_bundle_only_with_the_installed_provider() {
    let dir = tempfile::tempdir().unwrap();
    let spec = bundle_files(dir.path());
    assert!(
        CryptoProvider::get_default().is_none(),
        "test precondition: no provider is installed"
    );

    // Without an installed provider.
    let loaded = TlsBundle::load("internal", spec.clone());
    #[cfg(feature = "fips")]
    {
        use toolkit_security::tls::{NoCryptoProvider, TlsBundleError, tls_provider};

        assert_eq!(tls_provider().unwrap_err(), NoCryptoProvider);
        let err = loaded.unwrap_err();
        assert!(
            matches!(&err, TlsBundleError::NoCryptoProvider { bundle, .. } if bundle == "internal"),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("tls.bundles.internal"), "{text}");
        assert!(text.contains("init_crypto_provider"), "{text}");
    }
    #[cfg(not(feature = "fips"))]
    loaded.unwrap();

    // An injected provider needs no installed one, and does not become it.
    let injected = Arc::new(configured_provider());
    let bundle = TlsBundle::load_with(
        "internal",
        spec.clone(),
        Arc::clone(&injected),
        SystemTime::now(),
    )
    .unwrap();
    assert!(Arc::ptr_eq(bundle.provider(), &injected));
    assert!(CryptoProvider::get_default().is_none());

    // With an installed provider, that one is used.
    configured_provider().install_default().unwrap();
    let bundle = TlsBundle::load("internal", spec).unwrap();
    let installed = CryptoProvider::get_default().unwrap();
    assert!(Arc::ptr_eq(bundle.provider(), installed));
}

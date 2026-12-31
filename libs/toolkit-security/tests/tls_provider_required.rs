//! Which crypto provider a TLS bundle and a TLS listener use, in a process that
//! has not installed one (ADR-0013 "FIPS behaviour").
//!
//! The installed provider is process-wide and cannot be removed, so this is an
//! integration-test binary of its own with a single test.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::SystemTime;

use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use toolkit_security::tls::{
    ClientAuth, CryptoProvider, ServerTls, ServerTlsError, TlsBundle, TlsBundleSpec,
    configured_provider,
};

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

fn server(bundle: &Arc<TlsBundle>) -> Result<ServerTls, ServerTlsError> {
    ServerTls::new(Arc::clone(bundle), ClientAuth::Required, Vec::new())
}

/// A FIPS build builds a server config only on a host whose provider reports
/// FIPS (Windows in FIPS mode, a certified macOS); elsewhere the provider check
/// has passed when the config itself is what is refused.
fn assert_provider_accepted(result: Result<ServerTls, ServerTlsError>) {
    match result {
        Ok(_) => {}
        Err(ServerTlsError::Build { .. })
            if cfg!(feature = "fips") && !configured_provider().fips() => {}
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn a_fips_build_serves_tls_only_with_the_installed_provider() {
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
    assert_provider_accepted(ServerTls::with_bundle_provider(
        Arc::clone(&bundle),
        ClientAuth::Required,
        Vec::new(),
    ));
    #[cfg(feature = "fips")]
    {
        let err = server(&bundle).unwrap_err();
        assert!(
            matches!(&err, ServerTlsError::NoCryptoProvider { bundle, .. } if bundle == "internal"),
            "{err:?}"
        );
        assert!(err.to_string().contains("init_crypto_provider"), "{err}");
    }
    #[cfg(not(feature = "fips"))]
    server(&bundle).unwrap();
    assert!(CryptoProvider::get_default().is_none());

    // With an installed provider, that one is used.
    configured_provider().install_default().unwrap();
    #[cfg(feature = "fips")]
    {
        let err = server(&bundle).unwrap_err();
        assert!(
            matches!(err, ServerTlsError::OtherCryptoProvider { .. }),
            "{err:?}"
        );
    }
    #[cfg(not(feature = "fips"))]
    server(&bundle).unwrap();
    let bundle = TlsBundle::load("internal", spec).unwrap();
    let installed = CryptoProvider::get_default().unwrap();
    assert!(Arc::ptr_eq(bundle.provider(), installed));
    assert_provider_accepted(server(&bundle));
}

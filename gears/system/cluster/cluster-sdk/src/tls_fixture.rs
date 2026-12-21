//! An installation CA, one bundle and an mTLS listener for the TLS tests of the
//! remote client and its wiring (ADR-0013).

#![allow(clippy::expect_used)] // test fixture: an unusable fixture fails the test

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use tokio::net::TcpListener;
use toolkit::runtime::{TlsAccepted, TlsIncoming, TlsListenerOptions};
use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext};
use toolkit_security::tls::{ClientAuth, ServerTls, TlsBundle, TlsBundleSpec};

/// The bundle every context of this fixture defines and uses by default.
pub const BUNDLE: &str = "internal";

/// A CA dedicated to one test and a leaf for `localhost` issued by it, used as
/// the server and the client identity.
pub struct TlsFixture {
    dir: tempfile::TempDir,
    bundle: Arc<TlsBundle>,
}

impl TlsFixture {
    pub fn new() -> Self {
        // Already installed is fine; a FIPS build needs one.
        drop(toolkit_security::tls::configured_provider().install_default());
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().expect("a CA key"))
            .expect("a CA certificate");
        let key = KeyPair::generate().expect("a leaf key");
        let leaf = CertificateParams::new(vec!["localhost".to_owned()])
            .expect("leaf parameters")
            .signed_by(&key, &ca)
            .expect("a leaf certificate");
        let dir = tempfile::tempdir().expect("a temporary directory");
        let write = |name: &str, pem: String| {
            let path = dir.path().join(name);
            std::fs::write(&path, pem).expect("a PEM file");
            path
        };
        let spec = TlsBundleSpec::new(
            Some(write("tls.crt", leaf.pem())),
            Some(write("tls.key", key.serialize_pem())),
            Some(write("ca.crt", ca.pem())),
        )
        .with_reload_interval(Duration::ZERO);
        let bundle = TlsBundle::load(BUNDLE, spec).expect("a valid bundle");
        Self { dir, bundle }
    }

    /// [`Self::context`] with a default bundle that trusts the CA and has no
    /// certificate.
    pub fn context_without_identity(&self, mode: BetweenProcesses) -> ClientTlsContext {
        let spec = TlsBundleSpec::new(None, None, Some(self.dir.path().join("ca.crt")))
            .with_reload_interval(Duration::ZERO);
        let bundle = TlsBundle::load(BUNDLE, spec).expect("a valid bundle");
        ClientTlsContext::new(
            mode,
            BTreeMap::from([(BUNDLE.to_owned(), bundle)]),
            Some(BUNDLE),
        )
        .expect("the default bundle is defined")
    }

    /// The process TLS settings in `mode`, with [`BUNDLE`] as the default bundle.
    pub fn context(&self, mode: BetweenProcesses) -> ClientTlsContext {
        let bundles = BTreeMap::from([(BUNDLE.to_owned(), Arc::clone(&self.bundle))]);
        ClientTlsContext::new(mode, bundles, Some(BUNDLE)).expect("the default bundle is defined")
    }

    /// A listener on a loopback port that requires a client certificate and
    /// speaks `h2`, as grpc-hub does with `client_auth: required`.
    pub async fn mtls_listener(&self) -> MtlsListener {
        let tls = ServerTls::new(
            Arc::clone(&self.bundle),
            ClientAuth::Required,
            vec![b"h2".to_vec()],
        )
        .expect("a server config");
        let tcp = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = tcp.local_addr().expect("a bound address");
        let incoming = TlsIncoming::new(tcp, Arc::new(tls), &TlsListenerOptions::new("cluster"))
            .expect("a TLS listener");
        MtlsListener { incoming, addr }
    }
}

pub struct MtlsListener {
    incoming: TlsIncoming,
    addr: SocketAddr,
}

impl MtlsListener {
    /// The listener's address by host name, which no loopback exemption covers.
    pub fn uri(&self) -> String {
        format!("https://localhost:{}", self.addr.port())
    }

    /// Waits for a connection whose handshake completed and asserts that it
    /// negotiated `h2` and that the client presented a certificate.
    pub async fn assert_mtls_connection(&mut self) {
        let (stream, _): TlsAccepted = tokio::time::timeout(
            Duration::from_secs(10),
            std::future::poll_fn(|cx| self.incoming.poll_accept(cx)),
        )
        .await
        .expect("the client completes a TLS handshake");
        let (_, connection) = stream.get_ref();
        assert_eq!(connection.alpn_protocol(), Some(b"h2".as_slice()));
        assert_eq!(
            connection.peer_certificates().map(<[_]>::len),
            Some(1),
            "the client presents the bundle's certificate"
        );
    }
}

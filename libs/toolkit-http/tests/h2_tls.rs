//! The HTTP/2 TLS connector of gRPC channels (ADR-0013) against a real
//! rustls server: ALPN `h2`, the bundle's trust and identity, reloads, and
//! `https` only.

#[cfg(test)]
#[allow(dead_code, reason = "shared fixtures; this suite uses part of them")]
mod common;

#[cfg(test)]
mod tests {
    use super::common;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::SystemTime;

    use common::{install_crypto_provider, private_pki};
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use rustls_pki_types::CertificateDer;
    use tokio::net::TcpListener;
    use toolkit_http::H2TlsConnector;
    use toolkit_security::tls::{ReloadOutcome, TlsBundle, TlsBundleSpec, TlsMinVersion};
    use tower::ServiceExt;

    /// What the server saw of one handshake.
    struct Seen {
        alpn: Option<Vec<u8>>,
        client_leaf: Option<CertificateDer<'static>>,
    }

    /// Accept one TLS connection with `acceptor` and report it.
    async fn serve_one(
        acceptor: tokio_rustls::TlsAcceptor,
    ) -> (u16, tokio::task::JoinHandle<Option<Seen>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.ok()?;
            let stream = acceptor.accept(tcp).await.ok()?;
            let (_, connection) = stream.get_ref();
            Some(Seen {
                alpn: connection.alpn_protocol().map(<[u8]>::to_vec),
                client_leaf: connection
                    .peer_certificates()
                    .and_then(|chain| chain.first().cloned()),
            })
        });
        (port, task)
    }

    /// A client CA that issues the bundle's identity.
    struct ClientCa {
        issuer: CertifiedIssuer<'static, KeyPair>,
        dir: tempfile::TempDir,
    }

    impl ClientCa {
        fn new() -> Self {
            let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            Self {
                issuer: CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap(),
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn write(&self, name: &str, content: &str) -> PathBuf {
            let path = self.dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        }

        /// Write a fresh identity and `server_ca_pem` as the bundle files;
        /// returns the spec and the identity's leaf.
        fn write_bundle(&self, server_ca_pem: &str) -> (TlsBundleSpec, CertificateDer<'static>) {
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(vec!["worker".to_owned()])
                .unwrap()
                .signed_by(&key, &self.issuer)
                .unwrap();
            let spec = TlsBundleSpec::new(
                Some(self.write("tls.crt", &cert.pem())),
                Some(self.write("tls.key", &key.serialize_pem())),
                Some(self.write("ca.crt", server_ca_pem)),
            );
            (spec, cert.der().clone())
        }
    }

    async fn connect(connector: &H2TlsConnector, port: u16) -> Result<(), tower::BoxError> {
        connect_to(connector, &format!("https://localhost:{port}")).await
    }

    async fn connect_to(connector: &H2TlsConnector, uri: &str) -> Result<(), tower::BoxError> {
        let uri: http::Uri = uri.parse().unwrap();
        connector.clone().oneshot(uri).await.map(drop)
    }

    /// A server from the trusted CA whose certificate does not name the
    /// dialled host is refused.
    #[tokio::test]
    async fn refuses_a_trusted_server_with_the_wrong_name() {
        let server = private_pki("server");
        let client_ca = ClientCa::new();
        let (spec, _) = client_ca.write_bundle(&server.ca_pem);
        install_crypto_provider();
        let bundle = TlsBundle::load("internal", spec).unwrap();
        let connector = H2TlsConnector::new(Some(bundle), None).unwrap();
        let acceptor = || server.acceptor_with(None, vec![b"h2".to_vec()]);

        // The certificate names `localhost` only.
        let (port, seen) = serve_one(acceptor()).await;
        let err = connect_to(&connector, &format!("https://127.0.0.1:{port}"))
            .await
            .unwrap_err();
        assert!(common::is_wrong_name(err.as_ref()), "{err:?}");
        assert!(seen.await.unwrap().is_none(), "no handshake completed");

        let (port, _seen) = serve_one(acceptor()).await;
        connect(&connector, port).await.unwrap();
    }

    /// `min_version: tls13` refuses a server that speaks TLS 1.2 only; the
    /// default accepts it.
    #[tokio::test]
    async fn a_tls13_bundle_refuses_a_tls12_server() {
        let server = private_pki("server");
        let client_ca = ClientCa::new();
        let (spec, _) = client_ca.write_bundle(&server.ca_pem);
        install_crypto_provider();
        let connector = |spec| {
            let bundle = TlsBundle::load("internal", spec).unwrap();
            H2TlsConnector::new(Some(bundle), None).unwrap()
        };
        let acceptor = || server.acceptor_tls12_only(vec![b"h2".to_vec()]);

        let strict = connector(spec.clone().with_min_version(TlsMinVersion::Tls13));
        let (port, _seen) = serve_one(acceptor()).await;
        let err = connect(&strict, port).await.unwrap_err();
        assert!(common::is_version_refusal(err.as_ref()), "{err:?}");

        if common::client_has_tls12() {
            let (port, _seen) = serve_one(acceptor()).await;
            connect(&connector(spec), port).await.unwrap();
        }
    }

    /// The connector verifies the server against the bundle's `ca`, offers
    /// ALPN `h2` alone (the server also offers `http/1.1`) and presents the
    /// bundle's certificate.
    #[tokio::test]
    async fn negotiates_h2_and_presents_the_bundle_identity() {
        let server = private_pki("server");
        let client_ca = ClientCa::new();
        let (spec, leaf) = client_ca.write_bundle(&server.ca_pem);
        install_crypto_provider();
        let bundle = TlsBundle::load("internal", spec).unwrap();
        let connector = H2TlsConnector::new(Some(bundle), None).unwrap();

        let acceptor = server.acceptor_with(
            Some(client_ca.issuer.der().clone()),
            vec![b"http/1.1".to_vec(), b"h2".to_vec()],
        );
        let (port, seen) = serve_one(acceptor).await;
        connect(&connector, port).await.unwrap();
        let seen = seen.await.unwrap().expect("handshake completed");
        assert_eq!(seen.alpn.as_deref(), Some(&b"h2"[..]));
        assert_eq!(seen.client_leaf, Some(leaf));
    }

    /// After the bundle files change and reload, a new connection presents
    /// the new identity.
    #[tokio::test]
    async fn a_reloaded_identity_reaches_new_connections() {
        let server = private_pki("server");
        let client_ca = ClientCa::new();
        let (spec, first) = client_ca.write_bundle(&server.ca_pem);
        install_crypto_provider();
        let bundle = TlsBundle::load("internal", spec).unwrap();
        let connector = H2TlsConnector::new(Some(Arc::clone(&bundle)), None).unwrap();
        let acceptor =
            || server.acceptor_with(Some(client_ca.issuer.der().clone()), vec![b"h2".to_vec()]);

        let (port, seen) = serve_one(acceptor()).await;
        connect(&connector, port).await.unwrap();
        assert_eq!(
            seen.await.unwrap().unwrap().client_leaf,
            Some(first.clone())
        );

        let (_, second) = client_ca.write_bundle(&server.ca_pem);
        assert!(matches!(
            bundle.reload_if_changed(SystemTime::now()),
            ReloadOutcome::Reloaded { .. }
        ));
        let (port, seen) = serve_one(acceptor()).await;
        connect(&connector, port).await.unwrap();
        let presented = seen.await.unwrap().unwrap().client_leaf;
        assert_eq!(presented, Some(second));
        assert_ne!(presented, Some(first));
    }

    /// Without a bundle the `WebPKI` roots apply, which do not trust a private
    /// CA; and the connector never dials plaintext.
    #[tokio::test]
    async fn refuses_an_untrusted_server_and_plaintext() {
        install_crypto_provider();
        let server = private_pki("server");
        let connector = H2TlsConnector::new(None, None).unwrap();
        let (port, _seen) = serve_one(server.acceptor_with(None, vec![b"h2".to_vec()])).await;
        assert!(connect(&connector, port).await.is_err());

        let err = connector
            .clone()
            .oneshot("http://127.0.0.1:1".parse().unwrap())
            .await
            .map(drop)
            .unwrap_err();
        assert!(err.to_string().contains("https endpoints only"), "{err}");
    }
}

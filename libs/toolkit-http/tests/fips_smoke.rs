//! FIPS build smoke of ADR-0013 (`cpt-cf-adr-encryption-between-processes`,
//! "Confirmation", FIPS smoke): in a `--features fips` build, an mTLS
//! handshake through the TLS bundle path completes for REST (the
//! `HttpClient` with a bundle against a `ServerTls` listener config) and for
//! gRPC (the `H2TlsConnector`, ALPN `h2`), and both sides report `fips()`.
//!
//! Runs in the CI job "FIPS verification": on Linux through `make test-fips`
//! (AWS-LC FIPS) and on macOS in the corecrypto lane
//! (`cargo test -p cf-gears-toolkit-http --features fips`). The Windows lane
//! does not compile it: it runs `cargo check` on the library only, without
//! `--all-targets`.

#![cfg(feature = "fips")]

#[cfg(test)]
#[allow(dead_code, reason = "shared fixtures; this suite uses part of them")]
mod common;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, SanType};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use toolkit_http::{H2TlsConnector, HttpClientBuilder};
    use toolkit_security::tls::{ClientAuth, ServerTls, TlsBundle, TlsBundleSpec};
    use tower::ServiceExt;

    use super::common;

    /// What the server saw of one handshake.
    struct Seen {
        fips: bool,
        alpn: Option<Vec<u8>>,
        client_certificate: bool,
    }

    /// An installation CA with a server leaf for `localhost` and a client
    /// leaf, as bundle files.
    struct Pki {
        dir: tempfile::TempDir,
    }

    impl Pki {
        fn new() -> Self {
            common::install_crypto_provider();
            let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
            let pki = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            std::fs::write(pki.path("ca.crt"), ca.pem()).unwrap();
            for (name, san) in [("server", "localhost"), ("client", "worker")] {
                let key = KeyPair::generate().unwrap();
                let mut params = CertificateParams::new(vec![san.to_owned()]).unwrap();
                params
                    .subject_alt_names
                    .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
                let cert = params.signed_by(&key, &ca).unwrap();
                std::fs::write(pki.path(&format!("{name}.crt")), cert.pem()).unwrap();
                std::fs::write(pki.path(&format!("{name}.key")), key.serialize_pem()).unwrap();
            }
            pki
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn bundle(&self, name: &str) -> Arc<TlsBundle> {
            let spec = TlsBundleSpec::new(
                Some(self.path(&format!("{name}.crt"))),
                Some(self.path(&format!("{name}.key"))),
                Some(self.path("ca.crt")),
            );
            TlsBundle::load(name, spec).unwrap()
        }

        /// The listener config of the server bundle, `client_auth: required`,
        /// offering `alpn`; it must report `fips()`.
        fn server(&self, alpn: &[u8]) -> Arc<ServerTls> {
            let server = ServerTls::new(
                self.bundle("server"),
                ClientAuth::Required,
                vec![alpn.to_vec()],
            )
            .unwrap();
            assert!(server.fips(), "the server config reports fips()");
            Arc::new(server)
        }
    }

    /// Accept one TLS connection, report it, and answer one HTTP/1.1 request
    /// when `respond`.
    async fn serve_one(
        server: &ServerTls,
        respond: bool,
    ) -> (u16, tokio::task::JoinHandle<Option<Seen>>) {
        let acceptor = tokio_rustls::TlsAcceptor::from(server.config());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.ok()?;
            let mut stream = acceptor.accept(tcp).await.ok()?;
            let (_, connection) = stream.get_ref();
            let seen = Seen {
                fips: connection.fips(),
                alpn: connection.alpn_protocol().map(<[u8]>::to_vec),
                client_certificate: connection
                    .peer_certificates()
                    .is_some_and(|c| !c.is_empty()),
            };
            if respond && common::read_head(&mut stream).await.is_some() {
                drop(
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nfips-ok",
                        )
                        .await,
                );
            }
            Some(seen)
        });
        (port, task)
    }

    /// REST: the bundle client completes the mTLS handshake with the
    /// `ServerTls` config; both connections report `fips()`.
    #[tokio::test]
    async fn rest_mtls_through_the_bundle_path_is_fips() {
        let pki = Pki::new();
        let server = pki.server(b"http/1.1");
        let (port, seen) = serve_one(&server, true).await;
        // Building the client runs the FIPS hardening of the bundle's
        // client config, which refuses a config that does not report fips().
        let client = HttpClientBuilder::new()
            .retry(None)
            .deny_insecure_http()
            .tls_bundle(pki.bundle("client"))
            .build()
            .unwrap();
        let body = common::get_text(&client, &format!("https://localhost:{port}/"))
            .await
            .unwrap();
        assert_eq!(body, "fips-ok");
        let seen = seen.await.unwrap().expect("handshake completed");
        assert!(seen.fips, "the server connection reports fips()");
        assert!(seen.client_certificate, "the client presented its bundle");
    }

    /// gRPC: the `H2TlsConnector` on the bundle completes the mTLS handshake
    /// with ALPN `h2`; the client and the server connection report `fips()`.
    #[tokio::test]
    async fn grpc_mtls_through_the_bundle_path_is_fips() {
        let pki = Pki::new();
        let server = pki.server(b"h2");
        let (port, seen) = serve_one(&server, false).await;
        let connector = H2TlsConnector::new(Some(pki.bundle("client")), None).unwrap();
        let stream = connector
            .oneshot(format!("https://localhost:{port}").parse().unwrap())
            .await
            .unwrap();
        let hyper_rustls::MaybeHttpsStream::Https(tls) = stream else {
            panic!("the connector dialled plaintext");
        };
        let (_, connection) = tls.inner().get_ref();
        assert!(connection.fips(), "the client connection reports fips()");
        assert_eq!(connection.alpn_protocol(), Some(&b"h2"[..]));
        let seen = seen.await.unwrap().expect("handshake completed");
        assert!(seen.fips, "the server connection reports fips()");
        assert_eq!(seen.alpn.as_deref(), Some(&b"h2"[..]));
        assert!(seen.client_certificate, "the client presented its bundle");
    }
}

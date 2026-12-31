//! A client with a reloadable TLS bundle (ADR-0013) against real rustls
//! servers: private CA trust, the client certificate for mTLS, reloads of
//! trust and identity, plaintext only to a loopback IP literal, and the
//! connect filter below TLS.

#[cfg(test)]
#[allow(dead_code, reason = "shared fixtures; this suite uses part of them")]
mod common;

#[cfg(test)]
mod tests {
    use super::common;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;

    use common::{
        get_text, install_crypto_provider, private_pki, spawn_tls_server, spawn_tls_server_with,
    };
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use rustls_pki_types::CertificateDer;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use toolkit_http::{
        ConnectFilter, ExplicitProxy, HttpClient, HttpClientBuilder, HttpError, RedirectConfig,
        TransportSecurity,
    };
    use toolkit_security::tls::{ReloadOutcome, TlsBundle, TlsBundleSpec, TlsMinVersion};

    /// Bundle files in a temporary directory.
    struct BundleFiles {
        dir: tempfile::TempDir,
    }

    impl BundleFiles {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn write(&self, name: &str, content: &str) -> PathBuf {
            let path = self.dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        }

        /// A trust-only bundle for `ca_pem`.
        fn trust(&self, ca_pem: &str) -> TlsBundleSpec {
            TlsBundleSpec::new(None, None, Some(self.write("ca.crt", ca_pem)))
        }

        /// A bundle with a client identity issued by its own CA, trusting
        /// `ca_pem`. Returns the spec and the client CA (DER) a server checks.
        fn with_identity(&self, ca_pem: &str) -> (TlsBundleSpec, CertificateDer<'static>) {
            let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let client_ca =
                CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(vec!["worker".to_owned()])
                .unwrap()
                .signed_by(&key, &client_ca)
                .unwrap();
            let spec = TlsBundleSpec::new(
                Some(self.write("tls.crt", &cert.pem())),
                Some(self.write("tls.key", &key.serialize_pem())),
                Some(self.write("ca.crt", ca_pem)),
            );
            (spec, client_ca.der().clone())
        }
    }

    /// A client CA, and PEM certificate/key pairs it issues.
    struct ClientCa {
        issuer: CertifiedIssuer<'static, KeyPair>,
    }

    impl ClientCa {
        fn new() -> Self {
            let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            Self {
                issuer: CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap(),
            }
        }

        fn der(&self) -> CertificateDer<'static> {
            self.issuer.der().clone()
        }

        /// Write a fresh client identity and `ca_pem` as the bundle's files.
        fn write_bundle(&self, files: &BundleFiles, ca_pem: &str) -> TlsBundleSpec {
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(vec!["worker".to_owned()])
                .unwrap()
                .signed_by(&key, &self.issuer)
                .unwrap();
            TlsBundleSpec::new(
                Some(files.write("tls.crt", &cert.pem())),
                Some(files.write("tls.key", &key.serialize_pem())),
                Some(files.write("ca.crt", ca_pem)),
            )
        }
    }

    fn reload(bundle: &TlsBundle) {
        let outcome = bundle.reload_if_changed(SystemTime::now());
        assert!(
            matches!(outcome, ReloadOutcome::Reloaded { .. }),
            "{outcome:?}"
        );
    }

    fn load(spec: TlsBundleSpec) -> Arc<TlsBundle> {
        install_crypto_provider();
        TlsBundle::load("internal", spec).unwrap()
    }

    fn client(bundle: &Arc<TlsBundle>) -> HttpClient {
        HttpClientBuilder::new()
            .retry(None)
            .deny_insecure_http()
            .tls_bundle(Arc::clone(bundle))
            .build()
            .unwrap()
    }

    /// The failure is the server certificate, not some other transport error.
    fn is_unknown_issuer(err: &HttpError) -> bool {
        matches!(
            common::rustls_error(err),
            Some(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer
            ))
        )
    }

    /// A server from the trusted CA whose certificate does not name the
    /// dialled host is refused.
    #[tokio::test]
    async fn a_trusted_server_with_the_wrong_name_is_refused() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let client = client(&load(files.trust(&server.ca_pem)));
        // The certificate names `localhost` only.
        let port = spawn_tls_server(&server).await.port();
        let err = get_text(&client, &format!("https://127.0.0.1:{port}/"))
            .await
            .expect_err("the certificate does not name 127.0.0.1");
        assert!(common::is_wrong_name(&err), "{err:?}");
        let body = get_text(&client, &format!("https://localhost:{port}/"))
            .await
            .unwrap();
        assert_eq!(body, "tls-ok");
    }

    /// `min_version: tls13` refuses a server that speaks TLS 1.2 only; the
    /// default accepts it.
    #[tokio::test]
    async fn a_tls13_bundle_refuses_a_tls12_server() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let spec = files.trust(&server.ca_pem);
        let (addr, _) = spawn_tls_server_with(server.acceptor_tls12_only(Vec::new())).await;
        let url = format!("https://localhost:{}/", addr.port());

        let strict = load(spec.clone().with_min_version(TlsMinVersion::Tls13));
        let err = get_text(&client(&strict), &url)
            .await
            .expect_err("no shared TLS version");
        assert!(common::is_version_refusal(&err), "{err:?}");

        if common::client_has_tls12() {
            let body = get_text(&client(&load(spec)), &url).await.unwrap();
            assert_eq!(body, "tls-ok");
        }
    }

    #[tokio::test]
    async fn bundle_ca_is_trusted_and_a_foreign_ca_is_refused() {
        let ours = private_pki("ours");
        let foreign = private_pki("foreign");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&ours.ca_pem));
        let client = client(&bundle);

        let ok = spawn_tls_server(&ours).await;
        let body = get_text(&client, &format!("https://localhost:{}/", ok.port()))
            .await
            .unwrap();
        assert_eq!(body, "tls-ok");

        let other = spawn_tls_server(&foreign).await;
        let err = get_text(&client, &format!("https://localhost:{}/", other.port()))
            .await
            .expect_err("a server from another CA must be refused");
        assert!(is_unknown_issuer(&err), "{err:?}");
    }

    /// The bundle's `ca` replaces the `WebPKI` roots instead of adding to them: a
    /// bundle trusting only CA-A refuses a server whose CA was added as an extra
    /// root.
    #[tokio::test]
    async fn bundle_ca_replaces_the_other_roots() {
        let ours = private_pki("ours");
        let extra = private_pki("extra");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&ours.ca_pem));
        let client = HttpClientBuilder::new()
            .retry(None)
            .deny_insecure_http()
            .add_root_certificates_pem(extra.ca_pem.as_bytes())
            .unwrap()
            .tls_bundle(Arc::clone(&bundle))
            .build()
            .unwrap();
        let addr = spawn_tls_server(&extra).await;
        let err = get_text(&client, &format!("https://localhost:{}/", addr.port()))
            .await
            .expect_err("extra roots are not used with a bundle ca");
        assert!(is_unknown_issuer(&err), "{err:?}");
    }

    #[tokio::test]
    async fn bundle_identity_is_presented_for_mtls() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let (spec, client_ca) = files.with_identity(&server.ca_pem);
        let bundle = load(spec);
        let (addr, client_certs) =
            spawn_tls_server_with(server.acceptor_with(Some(client_ca), Vec::new())).await;
        let body = get_text(
            &client(&bundle),
            &format!("https://localhost:{}/", addr.port()),
        )
        .await
        .unwrap();
        assert_eq!(body, "tls-ok");
        assert_eq!(client_certs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bundle_and_client_auth_together_are_refused() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let (spec, _) = files.with_identity(&server.ca_pem);
        let bundle = load(spec);
        let cert = files.write("other.crt", "x");
        let err = HttpClientBuilder::new()
            .tls_bundle(bundle)
            .client_auth(toolkit_http::ClientAuthConfig::new(cert.clone(), cert))
            .build()
            .err()
            .expect("ambiguous identity");
        assert!(matches!(err, HttpError::Tls(_)), "{err:?}");
    }

    /// After the bundle moves from CA-A to CA-B, the same client refuses a CA-A
    /// server on a new connection and reaches a CA-B server: the reload applies
    /// without rebuilding the client.
    #[tokio::test]
    async fn reload_applies_to_new_connections() {
        let pki_a = private_pki("a");
        let pki_b = private_pki("b");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&pki_a.ca_pem));
        let client = client(&bundle);
        let server_a = spawn_tls_server(&pki_a).await;
        let server_b = spawn_tls_server(&pki_b).await;
        let url_a = format!("https://localhost:{}/", server_a.port());
        let url_b = format!("https://localhost:{}/", server_b.port());

        assert_eq!(get_text(&client, &url_a).await.unwrap(), "tls-ok");
        assert!(get_text(&client, &url_b).await.is_err());

        files.trust(&pki_b.ca_pem);
        assert!(matches!(
            bundle.reload_if_changed(SystemTime::now()),
            ReloadOutcome::Reloaded { generation: 2 }
        ));

        let err = get_text(&client, &url_a)
            .await
            .expect_err("CA-A is no longer trusted");
        assert!(is_unknown_issuer(&err), "{err:?}");
        assert_eq!(get_text(&client, &url_b).await.unwrap(), "tls-ok");
    }

    /// A failed reload keeps the client on the previous material.
    #[tokio::test]
    async fn failed_reload_keeps_the_client_working() {
        let pki = private_pki("a");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&pki.ca_pem));
        let client = client(&bundle);
        let url = format!("https://localhost:{}/", spawn_tls_server(&pki).await.port());
        files.write("ca.crt", "-----BEGIN CERTIFICATE-----\nhalf");
        assert!(matches!(
            bundle.reload_if_changed(SystemTime::now()),
            ReloadOutcome::Failed(_)
        ));
        assert_eq!(get_text(&client, &url).await.unwrap(), "tls-ok");
        assert_eq!(bundle.reload_failures(), 1);
    }

    /// Trust and identity rotate against the same host: each new connection
    /// after a reload uses the new `ca` and the new client certificate.
    #[tokio::test]
    async fn rotation_against_the_same_host() {
        let server = private_pki("server");
        let foreign = private_pki("foreign");
        let trusted_clients = ClientCa::new();
        let other_clients = ClientCa::new();
        let (addr, client_certs) =
            spawn_tls_server_with(server.acceptor_requiring(trusted_clients.der())).await;
        let url = format!("https://localhost:{}/", addr.port());
        let files = BundleFiles::new();

        // Generation 1: a trusted identity, but the wrong CA for the server.
        let bundle = load(trusted_clients.write_bundle(&files, &foreign.ca_pem));
        let client = client(&bundle);
        let err = get_text(&client, &url)
            .await
            .expect_err("server CA not trusted");
        assert!(is_unknown_issuer(&err), "{err:?}");

        // Generation 2: the server's CA. Same client, same host.
        trusted_clients.write_bundle(&files, &server.ca_pem);
        reload(&bundle);
        assert_eq!(get_text(&client, &url).await.unwrap(), "tls-ok");
        assert_eq!(client_certs.load(Ordering::SeqCst), 1);

        // Generation 3: an identity the server does not trust.
        other_clients.write_bundle(&files, &server.ca_pem);
        reload(&bundle);
        assert!(get_text(&client, &url).await.is_err());

        // Generation 4: a fresh trusted identity again.
        trusted_clients.write_bundle(&files, &server.ca_pem);
        reload(&bundle);
        assert_eq!(get_text(&client, &url).await.unwrap(), "tls-ok");
        assert_eq!(client_certs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_server_requiring_a_client_certificate_refuses_a_client_without_one() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&server.ca_pem));
        let (addr, client_certs) =
            spawn_tls_server_with(server.acceptor_requiring(ClientCa::new().der())).await;
        let url = format!("https://localhost:{}/", addr.port());
        assert!(get_text(&client(&bundle), &url).await.is_err());
        assert_eq!(client_certs.load(Ordering::SeqCst), 0);
    }

    /// Refuses the listed ports and records every address it was asked about.
    #[derive(Default)]
    struct DenyPorts {
        denied: Vec<u16>,
        asked: Mutex<Vec<SocketAddr>>,
    }

    impl DenyPorts {
        fn new(denied: &[u16]) -> Arc<Self> {
            Arc::new(Self {
                denied: denied.to_vec(),
                asked: Mutex::default(),
            })
        }
    }

    impl ConnectFilter for DenyPorts {
        fn check(&self, _host: &str, addr: &SocketAddr) -> Result<(), String> {
            self.asked.lock().unwrap().push(*addr);
            if self.denied.contains(&addr.port()) {
                Err("test policy".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn filtered_client(bundle: &Arc<TlsBundle>, filter: &Arc<DenyPorts>) -> HttpClient {
        HttpClientBuilder::new()
            .retry(None)
            .deny_insecure_http()
            .redirect(RedirectConfig::permissive())
            .tls_bundle(Arc::clone(bundle))
            .connect_filter(Arc::<DenyPorts>::clone(filter))
            .build()
            .unwrap()
    }

    /// A port that is listened on, to show that nothing dialed it: the backlog
    /// would hold the connection.
    struct Untouched(std::net::TcpListener);

    impl Untouched {
        fn new() -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            Self(listener)
        }

        fn port(&self) -> u16 {
            self.0.local_addr().unwrap().port()
        }

        fn assert_not_dialed(&self) {
            let err = self.0.accept().expect_err("the address was dialed");
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        }
    }

    /// The connect filter is asked before a client with a bundle dials: by the
    /// connector of the first bundle generation and by the one built after a
    /// reload.
    #[tokio::test]
    async fn the_connect_filter_holds_for_every_bundle_generation() {
        let server = private_pki("server");
        let clients = ClientCa::new();
        let files = BundleFiles::new();
        let bundle = load(clients.write_bundle(&files, &server.ca_pem));
        let (addr, client_certs) =
            spawn_tls_server_with(server.acceptor_requiring(clients.der())).await;
        let internal = Untouched::new();
        let filter = DenyPorts::new(&[internal.port()]);
        let client = filtered_client(&bundle, &filter);

        for generation in 1..=2 {
            if generation == 2 {
                clients.write_bundle(&files, &server.ca_pem);
                reload(&bundle);
            }
            let err = get_text(&client, &format!("https://localhost:{}/", internal.port()))
                .await
                .expect_err("the filter refuses the port");
            assert!(
                matches!(&err, HttpError::ConnectDenied { host, .. } if host == "localhost"),
                "generation {generation}: {err:?}"
            );
            internal.assert_not_dialed();

            // An allowed address is asked about too, and gets the bundle's
            // identity over mTLS.
            filter.asked.lock().unwrap().clear();
            let url = format!("https://localhost:{}/", addr.port());
            assert_eq!(get_text(&client, &url).await.unwrap(), "tls-ok");
            assert!(filter.asked.lock().unwrap().contains(&addr));
            assert_eq!(client_certs.load(Ordering::SeqCst), generation);
        }
    }

    /// A redirect sent over the bundle's TLS connection opens a new one, which
    /// goes through the filter as well.
    #[tokio::test]
    async fn the_connect_filter_holds_for_a_redirect_over_bundle_tls() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&server.ca_pem));
        let internal = Untouched::new();
        let location = format!("https://localhost:{}/", internal.port());
        let acceptor = server.acceptor();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            common::read_head(&mut tls).await.unwrap();
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\n\
                 connection: close\r\n\r\n"
            );
            tls.write_all(response.as_bytes()).await.unwrap();
            drop(tls.shutdown().await);
        });
        let filter = DenyPorts::new(&[internal.port()]);

        let err = get_text(
            &filtered_client(&bundle, &filter),
            &format!("https://localhost:{}/", addr.port()),
        )
        .await
        .expect_err("the filter refuses the redirect target");
        assert!(matches!(err, HttpError::ConnectDenied { .. }), "{err:?}");
        assert!(filter.asked.lock().unwrap().contains(&addr));
        internal.assert_not_dialed();
    }

    /// The filter cannot see what a proxy dials, with a bundle as without one.
    #[tokio::test]
    async fn a_connect_filter_with_a_proxy_and_a_bundle_fails_to_build() {
        let server = private_pki("server");
        let files = BundleFiles::new();
        let bundle = load(files.trust(&server.ca_pem));
        let result = HttpClientBuilder::new()
            .tls_bundle(bundle)
            .connect_filter(DenyPorts::new(&[]))
            .outbound_proxy(ExplicitProxy::all("http://127.0.0.1:3128"))
            .build();
        assert!(matches!(result, Err(HttpError::InvalidConfig(_))));
    }

    /// A plaintext server on 127.0.0.1 that redirects to `location`.
    async fn spawn_redirecting_server(location: String) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let location = location.clone();
                tokio::spawn(async move {
                    if common::read_head(&mut tcp).await.is_some() {
                        let response = format!(
                            "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: \
                             0\r\nconnection: close\r\n\r\n"
                        );
                        drop(tcp.write_all(response.as_bytes()).await);
                    }
                });
            }
        });
        addr
    }

    /// The loopback exemption covers the dialled address of every hop: a
    /// redirect from a loopback literal to a plaintext host name is refused,
    /// and the target receives nothing.
    #[tokio::test]
    async fn a_redirect_from_loopback_to_a_plaintext_host_name_is_refused() {
        install_crypto_provider();
        let (target, target_hits) = spawn_counting_plain_server().await;
        let start = spawn_redirecting_server(format!("http://localhost:{}/", target.port())).await;
        let client = HttpClientBuilder::new()
            .retry(None)
            .transport(TransportSecurity::TlsOnlyExceptLoopback)
            .redirect(toolkit_http::RedirectConfig::for_testing())
            .build()
            .unwrap();
        let err = get_text(&client, &format!("http://127.0.0.1:{}/", start.port()))
            .await
            .expect_err("the redirect target is a plaintext host name");
        let text = format!("{err:?} {err}");
        assert!(text.contains("loopback IP literal"), "{text}");
        assert_eq!(target_hits.load(Ordering::SeqCst), 0, "nothing was dialled");

        // The counter works, and it was read after every earlier connection:
        // the listener accepts in order.
        get_text(&client, &format!("http://127.0.0.1:{}/", target.port()))
            .await
            .unwrap();
        assert_eq!(target_hits.load(Ordering::SeqCst), 1, "only this request");
    }

    /// A plaintext server answering `200 plain-ok`.
    async fn spawn_plain_server() -> std::net::SocketAddr {
        spawn_counting_plain_server().await.0
    }

    /// [`spawn_plain_server`] that also counts the connections it accepts.
    async fn spawn_counting_plain_server() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    if common::read_head(&mut tcp).await.is_some() {
                        drop(
                            tcp.write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nplain-ok",
                            )
                            .await,
                        );
                    }
                });
            }
        });
        (addr, hits)
    }

    /// `TlsOnlyExceptLoopback` (the client side of `native`): plaintext to a
    /// loopback IP literal works; `localhost` by name and any other host are
    /// refused before anything is sent.
    #[tokio::test]
    async fn plaintext_only_to_a_loopback_ip_literal() {
        install_crypto_provider();
        let addr = spawn_plain_server().await;
        let client = HttpClientBuilder::new()
            .retry(None)
            .transport(TransportSecurity::TlsOnlyExceptLoopback)
            .build()
            .unwrap();
        let body = get_text(&client, &format!("http://127.0.0.1:{}/", addr.port()))
            .await
            .unwrap();
        assert_eq!(body, "plain-ok");

        for url in [
            format!("http://localhost:{}/", addr.port()),
            "http://orders.gears.svc:8080/".to_owned(),
        ] {
            let err = get_text(&client, &url).await.expect_err(&url);
            assert!(
                matches!(err, HttpError::InvalidScheme { .. }),
                "{url}: {err:?}"
            );
        }

        // A strict client refuses the loopback literal too.
        let strict = HttpClientBuilder::new()
            .retry(None)
            .deny_insecure_http()
            .build()
            .unwrap();
        let err = get_text(&strict, &format!("http://127.0.0.1:{}/", addr.port()))
            .await
            .expect_err("TlsOnly has no exemption");
        assert!(matches!(err, HttpError::InvalidScheme { .. }), "{err:?}");
    }

    /// `LoopbackOnly` (the client side of the secure profile under mode
    /// `none`): a loopback IP literal works; every other host is refused
    /// whatever the scheme, `https` included, before anything is sent; a
    /// redirect away from loopback is refused too.
    #[tokio::test]
    async fn loopback_only_refuses_every_other_host_on_any_scheme() {
        install_crypto_provider();
        let addr = spawn_plain_server().await;
        let client = HttpClientBuilder::new()
            .retry(None)
            .transport(TransportSecurity::LoopbackOnly)
            .redirect(toolkit_http::RedirectConfig::for_testing())
            .build()
            .unwrap();
        let body = get_text(&client, &format!("http://127.0.0.1:{}/", addr.port()))
            .await
            .unwrap();
        assert_eq!(body, "plain-ok");

        for url in [
            format!("http://localhost:{}/", addr.port()),
            format!("https://localhost:{}/", addr.port()),
            "https://orders.gears.svc:8443/".to_owned(),
        ] {
            let err = get_text(&client, &url).await.expect_err(&url);
            let text = format!("{err:?} {err}");
            assert!(text.contains("LoopbackOnly"), "{url}: {text}");
        }

        let start = spawn_redirecting_server(format!("https://localhost:{}/", addr.port())).await;
        let err = get_text(&client, &format!("http://127.0.0.1:{}/", start.port()))
            .await
            .expect_err("the redirect target is not loopback");
        let text = format!("{err:?} {err}");
        assert!(text.contains("LoopbackOnly"), "{text}");
    }

    #[test]
    fn allows_host_matrix() {
        let t = TransportSecurity::LoopbackOnly;
        assert!(t.allows_host("127.0.0.1"));
        assert!(t.allows_host("[::1]"));
        assert!(!t.allows_host("localhost"));
        assert!(!t.allows_host("orders.gears.svc"));
        assert!(t.allows_plaintext_to("127.0.0.1"));
        assert!(!t.allows_plaintext_to("orders"));
        for other in [
            TransportSecurity::TlsOnly,
            TransportSecurity::TlsOnlyExceptLoopback,
            TransportSecurity::AllowInsecureHttp,
        ] {
            assert!(other.allows_host("orders.gears.svc"), "{other:?}");
        }
        let strict = TransportSecurity::LoopbackTlsOnly;
        assert!(strict.allows_host("127.0.0.1") && !strict.allows_host("localhost"));
        assert!(!strict.allows_plaintext_to("127.0.0.1"));
    }

    /// Restricting to loopback keeps the scheme rule: a TLS-only transport
    /// stays TLS-only.
    #[test]
    fn restricted_to_loopback_keeps_the_scheme_rule() {
        for (from, to) in [
            (
                TransportSecurity::TlsOnly,
                TransportSecurity::LoopbackTlsOnly,
            ),
            (
                TransportSecurity::LoopbackTlsOnly,
                TransportSecurity::LoopbackTlsOnly,
            ),
            (
                TransportSecurity::TlsOnlyExceptLoopback,
                TransportSecurity::LoopbackOnly,
            ),
            (
                TransportSecurity::AllowInsecureHttp,
                TransportSecurity::LoopbackOnly,
            ),
            (
                TransportSecurity::LoopbackOnly,
                TransportSecurity::LoopbackOnly,
            ),
        ] {
            assert_eq!(from.restricted_to_loopback(), to, "{from:?}");
        }
    }

    #[test]
    fn allows_plaintext_to_matrix() {
        let t = TransportSecurity::TlsOnlyExceptLoopback;
        assert!(t.allows_plaintext_to("127.0.0.1"));
        assert!(t.allows_plaintext_to("[::1]"));
        assert!(!t.allows_plaintext_to("localhost"));
        assert!(!t.allows_plaintext_to("orders"));
        assert!(!TransportSecurity::TlsOnly.allows_plaintext_to("127.0.0.1"));
        assert!(TransportSecurity::AllowInsecureHttp.allows_plaintext_to("orders"));
    }
}

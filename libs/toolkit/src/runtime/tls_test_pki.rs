//! Test PKI for the TLS listener tests: an installation CA with a server
//! leaf for `127.0.0.1` and client leaves, and a foreign CA.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use toolkit_security::tls::{ClientAuth, ServerTls, TlsBundle, TlsBundleSpec};

pub fn install_provider() {
    drop(toolkit_security::tls::configured_provider().install_default());
}

fn ca(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, format!("{name} test CA"));
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

/// The installation CA, a foreign CA and bundle files in a temporary
/// directory.
pub struct TestPki {
    dir: tempfile::TempDir,
    ca: CertifiedIssuer<'static, KeyPair>,
    foreign: CertifiedIssuer<'static, KeyPair>,
}

impl TestPki {
    /// Writes `ca.crt`, `foreign-ca.crt` and a server leaf for `127.0.0.1`
    /// and `orders.gears.svc` (`tls.crt`, `tls.key`).
    pub fn new() -> Self {
        install_provider();
        let pki = Self {
            dir: tempfile::tempdir().unwrap(),
            ca: ca("installation"),
            foreign: ca("foreign"),
        };
        std::fs::write(pki.path("ca.crt"), pki.ca.pem()).unwrap();
        std::fs::write(pki.path("foreign-ca.crt"), pki.foreign.pem()).unwrap();
        pki.rotate_server_leaf();
        pki
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Write a new server leaf (new key, new serial) over `tls.crt` and
    /// `tls.key`; returns its DER.
    pub fn rotate_server_leaf(&self) -> CertificateDer<'static> {
        let (cert, key, der) = self.next_server_leaf();
        std::fs::write(self.path("tls.crt"), cert).unwrap();
        std::fs::write(self.path("tls.key"), key).unwrap();
        der
    }

    /// A new server leaf (new key, new serial) for the same names, not
    /// written: its certificate PEM, key PEM and DER.
    pub fn next_server_leaf(&self) -> (String, String, CertificateDer<'static>) {
        self.server_leaf_for("orders.gears.svc")
    }

    /// As [`Self::next_server_leaf`], for `127.0.0.1` and the DNS name
    /// `host`.
    pub fn server_leaf_for(&self, host: &str) -> (String, String, CertificateDer<'static>) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![host.to_owned()]).unwrap();
        params
            .subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
        let cert = params.signed_by(&key, &self.ca).unwrap();
        (cert.pem(), key.serialize_pem(), cert.der().clone())
    }

    /// The server bundle (`tls.crt`, `tls.key`, and `ca.crt` when `ca`),
    /// without a reloader.
    pub fn server_bundle(&self, ca: bool) -> Arc<TlsBundle> {
        let spec = TlsBundleSpec::new(
            Some(self.path("tls.crt")),
            Some(self.path("tls.key")),
            ca.then(|| self.path("ca.crt")),
        )
        .with_reload_interval(Duration::ZERO);
        TlsBundle::load("server", spec).unwrap()
    }

    pub fn server_tls(&self, client_auth: ClientAuth) -> Arc<ServerTls> {
        Arc::new(
            ServerTls::new(
                self.server_bundle(true),
                client_auth,
                vec![b"http/1.1".to_vec()],
            )
            .unwrap(),
        )
    }

    /// A client bundle trusting the installation CA, with an identity issued
    /// by the installation CA (`Some(false)`), the foreign CA
    /// (`Some(true)`), or none (`None`).
    pub fn client_bundle(&self, identity: Option<bool>) -> Arc<TlsBundle> {
        let (certificate, private_key) = match identity {
            None => (None, None),
            Some(foreign) => {
                let issuer = if foreign { &self.foreign } else { &self.ca };
                let name = if foreign { "foreign-client" } else { "client" };
                let key = KeyPair::generate().unwrap();
                let cert = CertificateParams::new(vec!["worker".to_owned()])
                    .unwrap()
                    .signed_by(&key, issuer)
                    .unwrap();
                let cert_path = self.path(&format!("{name}.crt"));
                let key_path = self.path(&format!("{name}.key"));
                std::fs::write(&cert_path, cert.pem()).unwrap();
                std::fs::write(&key_path, key.serialize_pem()).unwrap();
                (Some(cert_path), Some(key_path))
            }
        };
        let spec = TlsBundleSpec::new(certificate, private_key, Some(self.path("ca.crt")))
            .with_reload_interval(Duration::ZERO);
        TlsBundle::load_with(
            "client",
            spec,
            toolkit_security::tls::tls_provider().unwrap(),
            SystemTime::now(),
        )
        .unwrap()
    }

    /// A TLS-1 REST client with `bundle` that requires TLS and never retries.
    pub fn http_client(bundle: Arc<TlsBundle>) -> toolkit_http::HttpClient {
        toolkit_http::HttpClientBuilder::new()
            .retry(None)
            .timeout(Duration::from_secs(5))
            .deny_insecure_http()
            .tls_bundle(bundle)
            .build()
            .unwrap()
    }

    /// A raw rustls client connector trusting the installation CA, with the
    /// identity of `bundle` (a client bundle) when it has one.
    pub fn raw_connector(bundle: &TlsBundle) -> tokio_rustls::TlsConnector {
        let material = bundle.current();
        let roots = material.trust().unwrap().as_ref().clone();
        let builder = rustls::ClientConfig::builder_with_provider(
            toolkit_security::tls::tls_provider().unwrap(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
        let config = match material.identity() {
            Some(key) => builder
                .with_client_auth_cert(key.cert.clone(), client_key(bundle))
                .unwrap(),
            None => builder.with_no_client_auth(),
        };
        tokio_rustls::TlsConnector::from(Arc::new(config))
    }
}

/// The private key of a client bundle, read back from its file.
fn client_key(bundle: &TlsBundle) -> rustls::pki_types::PrivateKeyDer<'static> {
    use rustls::pki_types::pem::PemObject as _;
    let path = bundle.spec().private_key.as_ref().unwrap();
    rustls::pki_types::PrivateKeyDer::from_pem_file(path).unwrap()
}

/// A completed TLS connection to `addr` for the name `127.0.0.1`.
pub async fn connect(
    connector: &tokio_rustls::TlsConnector,
    addr: SocketAddr,
) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let name = ServerName::IpAddress(addr.ip().into());
    connector.connect(name, tcp).await
}

/// One HTTP/1.1 keep-alive `GET path` on an open stream; returns the status.
/// Reads one response with a `Content-Length` body.
pub async fn get_on<S>(stream: &mut S, path: &str) -> std::io::Result<u16>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(end) = text.find("\r\n\r\n") {
            let head = &text[..end];
            let length: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + length {
                let status = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                return Ok(status);
            }
        }
    }
}

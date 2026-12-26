//! The transport against a TLS server signed by a private CA: `tls.ca_file`
//! makes the server trusted, `tls.client_*_file` present a client certificate.
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use secrecy::SecretString;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::config::VaultTlsConfig;

const BODY: &str = r#"{"ok":true}"#;

fn install_crypto_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        drop(toolkit_security::tls::configured_provider().install_default());
    });
}

fn new_ca(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, format!("{name} test CA"));
    CertifiedIssuer::self_signed(params, KeyPair::generate().expect("ca key")).expect("ca")
}

/// A certificate for `name` signed by `ca`, with its private key.
fn issue(ca: &CertifiedIssuer<'static, KeyPair>, name: &str) -> (Certificate, KeyPair) {
    let key = KeyPair::generate().expect("leaf key");
    let cert = CertificateParams::new(vec![name.to_owned()])
        .expect("leaf params")
        .signed_by(&key, ca)
        .expect("leaf");
    (cert, key)
}

/// Serves `localhost` over TLS with the given leaf, optionally asking (not
/// requiring) a client certificate issued by `client_ca`, and answers every
/// request with `200` and a JSON body. The counter holds the handshakes in
/// which the client presented a certificate.
async fn spawn_tls_server(
    cert: CertificateDer<'static>,
    key: &KeyPair,
    client_ca: Option<CertificateDer<'static>>,
) -> (SocketAddr, Arc<AtomicUsize>) {
    install_crypto_provider();
    let provider = Arc::new(toolkit_security::tls::configured_provider());
    let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .expect("server TLS versions");
    let builder = match client_ca {
        None => builder.with_no_client_auth(),
        Some(ca) => {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(ca).expect("client ca");
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                provider,
            )
            .allow_unauthenticated()
            .build()
            .expect("verifier");
            builder.with_client_cert_verifier(verifier)
        }
    };
    let key: PrivateKeyDer<'static> = PrivatePkcs8KeyDer::from(key.serialize_der()).into();
    let config = builder
        .with_single_cert(vec![cert], key)
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let client_certs = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&client_certs);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                // A failed handshake is the point of the control test.
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                if tls.get_ref().1.peer_certificates().is_some() {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                if read_head(&mut tls).await {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{BODY}",
                        BODY.len()
                    );
                    drop(tls.write_all(response.as_bytes()).await);
                    drop(tls.shutdown().await);
                }
            });
        }
    });
    (addr, client_certs)
}

/// Reads up to the end of the request head; `false` when the peer closed first.
async fn read_head<S: AsyncReadExt + Unpin>(stream: &mut S) -> bool {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(1) if buf.len() < 16 * 1024 => buf.push(byte[0]),
            _ => return false,
        }
    }
    true
}

fn write_file(dir: &tempfile::TempDir, name: &str, content: &str) -> String {
    let path = dir.path().join(name);
    std::fs::write(&path, content).expect("write");
    path.to_string_lossy().into_owned()
}

fn config_for(addr: SocketAddr, tls: Option<VaultTlsConfig>) -> VaultCredStorePluginConfig {
    VaultCredStorePluginConfig {
        address: format!("https://localhost:{}", addr.port()),
        token: Some(SecretString::from("test-token")),
        tls,
        ..VaultCredStorePluginConfig::default()
    }
}

fn get(addr: SocketAddr) -> VaultRequest {
    VaultRequest {
        method: HttpMethod::Get,
        url: format!(
            "https://localhost:{}/v1/secret/data/credstore/t/r",
            addr.port()
        ),
        json_body: None,
    }
}

#[tokio::test]
async fn a_server_signed_by_the_configured_ca_is_trusted() {
    let ca = new_ca("server");
    let (cert, key) = issue(&ca, "localhost");
    let (addr, _) = spawn_tls_server(cert.der().clone(), &key, None).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = config_for(
        addr,
        Some(VaultTlsConfig {
            ca_file: Some(write_file(&dir, "ca.pem", &ca.pem())),
            ..VaultTlsConfig::default()
        }),
    );

    let got = HttpTransport::from_config(&cfg)
        .expect("builds")
        .send(get(addr))
        .await
        .expect("the server is trusted through `tls.ca_file`");
    assert_eq!(got.status, 200);
    assert_eq!(got.body, BODY);
}

#[tokio::test]
async fn a_server_signed_by_an_unknown_ca_is_rejected() {
    let ca = new_ca("server");
    let (cert, key) = issue(&ca, "localhost");
    let (addr, _) = spawn_tls_server(cert.der().clone(), &key, None).await;

    let got = HttpTransport::from_config(&config_for(addr, None))
        .expect("builds")
        .send(get(addr))
        .await;
    assert!(got.is_err(), "an unknown CA must not be trusted: {got:?}");
}

#[tokio::test]
async fn the_configured_client_certificate_is_presented() {
    let server_ca = new_ca("server");
    let client_ca = new_ca("client");
    let (cert, key) = issue(&server_ca, "localhost");
    let (addr, client_certs) =
        spawn_tls_server(cert.der().clone(), &key, Some(client_ca.der().clone())).await;
    let (client_cert, client_key) = issue(&client_ca, "vault-client");
    let dir = tempfile::tempdir().expect("tempdir");
    let client_cert_pem = client_cert.pem();
    let cfg = config_for(
        addr,
        Some(VaultTlsConfig {
            ca_file: Some(write_file(&dir, "ca.pem", &server_ca.pem())),
            client_cert_file: Some(write_file(&dir, "client.pem", &client_cert_pem)),
            client_key_file: Some(write_file(&dir, "client.key", &client_key.serialize_pem())),
        }),
    );

    let got = HttpTransport::from_config(&cfg)
        .expect("builds")
        .send(get(addr))
        .await
        .expect("ok");
    assert_eq!(got.status, 200);
    assert_eq!(client_certs.load(Ordering::SeqCst), 1);
}

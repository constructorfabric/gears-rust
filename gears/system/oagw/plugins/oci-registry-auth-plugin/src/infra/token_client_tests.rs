//! The client against a real TLS server.

use std::sync::{Arc, Mutex};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls_pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

const AUTHORIZATION_VALUE: &str = "Basic dXNlcjpzM2NyM3Q=";
const TIMEOUT: Duration = Duration::from_secs(5);

/// A TLS server for `localhost` that gives every request one answer.
struct Endpoint {
    port: u16,
    ca_pem: String,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Endpoint {
    async fn answering(response: String) -> Self {
        Self::start(response, false).await
    }

    /// With `stall`, the connection stays open after the response.
    async fn start(response: String, stall: bool) -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .signed_by(&key, &Issuer::new(ca, ca_key))
            .unwrap();
        let provider = Arc::new(toolkit_security::tls::configured_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                // A client that does not trust the certificate stops here.
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    continue;
                };
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    match tls.read_u8().await {
                        Ok(byte) => head.push(byte),
                        Err(_) => break,
                    }
                }
                seen.lock().unwrap().push(String::from_utf8(head).unwrap());
                tls.write_all(response.as_bytes()).await.ok();
                if stall {
                    tls.flush().await.ok();
                    std::future::pending::<()>().await;
                }
                tls.shutdown().await.ok();
            }
        });
        Self {
            port,
            ca_pem: ca_cert.pem(),
            heads,
        }
    }

    async fn json(body: &str) -> Self {
        Self::answering(http_response("200 OK", "", body)).await
    }

    async fn fetch(&self, scope: Option<&str>) -> Result<IssuedToken, PluginError> {
        let client = HttpTokenClient::new(TIMEOUT, Some(self.ca_pem.as_bytes())).unwrap();
        self.fetch_with(&client, scope).await
    }

    async fn fetch_with(
        &self,
        client: &HttpTokenClient,
        scope: Option<&str>,
    ) -> Result<IssuedToken, PluginError> {
        let endpoint = Url::parse(&format!("https://localhost:{}/token", self.port)).unwrap();
        client
            .fetch(TokenRequest {
                endpoint: &endpoint,
                service: Some("registry.example.com"),
                scope,
                authorization: AUTHORIZATION_VALUE,
            })
            .await
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }
}

fn http_response(status: &str, header: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{header}content-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn the_request_carries_scope_service_and_credentials() {
    let endpoint = Endpoint::json(r#"{"token":"tok","expires_in":300}"#).await;

    let issued = endpoint
        .fetch(Some("repository:a/b:pull,push"))
        .await
        .unwrap();

    assert_eq!(issued.token.as_str(), "tok");
    assert_eq!(issued.lifetime, Duration::from_mins(5));
    let heads = endpoint.heads();
    assert_eq!(heads.len(), 1);
    assert!(
        heads[0].starts_with(
            "GET /token?service=registry.example.com&scope=repository%3Aa%2Fb%3Apull%2Cpush HTTP/1.1"
        ),
        "{}",
        heads[0]
    );
    assert!(heads[0].contains(AUTHORIZATION_VALUE), "{}", heads[0]);
}

#[test]
fn either_token_field_is_read() {
    for (body, token, secs) in [
        (
            r#"{"token":"a","access_token":"b","expires_in":90}"#,
            "a",
            90,
        ),
        (r#"{"access_token":"b","issued_at":"yesterday"}"#, "b", 60),
        (r#"{"token":"","access_token":"b"}"#, "b", 60),
    ] {
        let issued = parse(body.as_bytes()).unwrap_or_else(|e| panic!("{body}: {e}"));
        assert_eq!(issued.token.as_str(), token);
        assert_eq!(issued.lifetime, Duration::from_secs(secs));
    }
    for body in [
        "",
        "tok",
        "{}",
        r#"{"token":null}"#,
        r#"{"token":"a","expires_in":-1}"#,
    ] {
        assert!(
            matches!(
                parse(body.as_bytes()),
                Err(PluginError::InvalidTokenResponse(_))
            ),
            "{body}"
        );
    }
}

/// A token issued earlier lives shorter; a clock behind the endpoint's does
/// not make it live longer.
#[test]
fn the_lifetime_counts_from_issued_at() {
    let now = OffsetDateTime::parse("2026-12-31T12:00:00Z", &Rfc3339).unwrap();
    for (issued_at, secs) in [
        ("2026-12-31T12:00:00Z", 300),
        ("2026-12-31T11:55:10Z", 10),
        ("2026-12-31T14:55:10+03:00", 10),
        ("2026-12-31T11:00:00Z", 0),
        ("2026-12-31T12:10:00.123456789Z", 300),
    ] {
        let body = format!(r#"{{"token":"a","expires_in":300,"issued_at":"{issued_at}"}}"#);
        let response: TokenResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(
            response.lifetime(now),
            Duration::from_secs(secs),
            "{issued_at}"
        );
    }
}

/// The password goes to the endpoint only, also when it answers with a
/// redirect.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let target = Endpoint::json(r#"{"token":"stolen"}"#).await;
    for status in [
        "301 Moved Permanently",
        "302 Found",
        "307 Temporary Redirect",
    ] {
        let location = format!("location: https://localhost:{}/token\r\n", target.port);
        let endpoint = Endpoint::answering(http_response(status, &location, "")).await;

        // The client trusts both servers.
        let both = format!("{}{}", endpoint.ca_pem, target.ca_pem);
        let client = HttpTokenClient::new(TIMEOUT, Some(both.as_bytes())).unwrap();
        let result = endpoint.fetch_with(&client, None).await;

        assert!(
            matches!(result, Err(PluginError::InvalidTokenResponse(_))),
            "{status}"
        );
        assert_eq!(endpoint.heads().len(), 1);
    }
    assert!(target.heads().is_empty());
}

#[tokio::test]
async fn plain_http_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let client = HttpTokenClient::new(TIMEOUT, None).unwrap();

    let result = client
        .fetch(TokenRequest {
            endpoint: &Url::parse(&url).unwrap(),
            service: None,
            scope: None,
            authorization: AUTHORIZATION_VALUE,
        })
        .await;

    assert!(result.is_err());
    let accepted = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
    assert!(accepted.is_err(), "the client connected");
}

#[tokio::test]
async fn an_untrusted_certificate_stops_the_request() {
    let endpoint = Endpoint::json(r#"{"token":"tok"}"#).await;
    let client = HttpTokenClient::new(Duration::from_secs(1), None).unwrap();

    let result = endpoint.fetch_with(&client, None).await;

    assert!(matches!(
        result,
        Err(PluginError::TokenEndpointUnavailable(_))
    ));
    assert!(endpoint.heads().is_empty(), "the password was sent");
}

#[test]
fn each_status_maps_to_its_error() {
    for (status, expected) in [
        (400, PluginError::Rejected("")),
        (401, PluginError::Rejected("")),
        (403, PluginError::Rejected("")),
        (408, PluginError::TokenEndpointUnavailable("")),
        (429, PluginError::TokenEndpointUnavailable("")),
        (500, PluginError::TokenEndpointUnavailable("")),
        (503, PluginError::TokenEndpointUnavailable("")),
        (204, PluginError::InvalidTokenResponse("")),
        (302, PluginError::InvalidTokenResponse("")),
        (404, PluginError::InvalidTokenResponse("")),
    ] {
        let got = refused(StatusCode::from_u16(status).unwrap());
        assert_eq!(
            std::mem::discriminant(&got),
            std::mem::discriminant(&expected),
            "{status}: {got:?}"
        );
    }
}

#[tokio::test]
async fn an_oversized_response_is_refused() {
    let endpoint = Endpoint::json(&"x".repeat(MAX_RESPONSE_BYTES + 1)).await;
    let result = endpoint.fetch(None).await;
    assert!(matches!(result, Err(PluginError::InvalidTokenResponse(_))));
}

/// The limit covers the body too, not only the response head.
#[tokio::test]
async fn a_stalled_body_ends_at_the_timeout() {
    // Announces more than it sends, then keeps the connection open.
    let head = "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{";
    let endpoint = Endpoint::start(head.to_owned(), true).await;
    let ca = Some(endpoint.ca_pem.as_bytes());
    let client = HttpTokenClient::new(Duration::from_millis(500), ca).unwrap();

    let result = tokio::time::timeout(TIMEOUT, endpoint.fetch_with(&client, None))
        .await
        .expect("the client's own limit ends the exchange");

    assert!(matches!(
        result,
        Err(PluginError::TokenEndpointUnavailable(
            "the token request timed out"
        ))
    ));
    assert_eq!(endpoint.heads().len(), 1, "the head was answered");
}

#[test]
fn an_unusable_ca_bundle_is_refused() {
    assert!(HttpTokenClient::new(TIMEOUT, Some(b"not pem")).is_err());
}

/// No event of any crate, at any level, shows the password or the token.
///
/// The subscriber is the process's: a scoped one misses events when other
/// tests run in parallel. No other test here sets one, and what they log
/// must show no secret either.
#[tokio::test]
async fn nothing_secret_is_logged() {
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let ok = Endpoint::json(r#"{"token":"s3cr3t-token"}"#).await;
    ok.fetch(None).await.unwrap();
    let refused = Endpoint::answering(http_response("401 Unauthorized", "", "s3cr3t-body")).await;
    assert!(refused.fetch(None).await.is_err());
    let garbage = Endpoint::json(r#"{"token":"s3cr3t-token","expires_in":"x"}"#).await;
    assert!(garbage.fetch(None).await.is_err());

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("token request refused"), "{logs}");
    for leak in ["dXNlcjpzM2NyM3Q", "s3cr3t"] {
        assert!(!logs.contains(leak), "a log line shows {leak}: {logs}");
    }
}

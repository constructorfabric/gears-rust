//! The HTTPS listener and the three `OpenID` routes: discovery, JWKS and the
//! client-credentials token endpoint.
//!
//! HTTP/1.1 is served by hand, as the OIDC plugin's own TLS test `IdP` does:
//! read the request head, read a body of `content-length` bytes, answer with
//! a `content-length` body, and keep the connection open for the next
//! request. A stalled client's token request gets no answer: the connection
//! stays open, unanswered, until the client closes it.

use std::sync::Arc;
use std::time::SystemTime;

use base64::Engine as _;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use crate::claims::{Persona, TestClaims};
use crate::clients::Clients;
use crate::keys::Keys;

const DISCOVERY_PATH: &str = "/.well-known/openid-configuration";
const JWKS_PATH: &str = "/protocol/openid-connect/certs";
const TOKEN_PATH: &str = "/protocol/openid-connect/token";

/// A request head larger than this is refused by closing the connection.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// A request body larger than this is refused by closing the connection.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// The workers whose client credentials the token endpoint accepts.
const WORKERS: [Persona; 2] = [Persona::WorkerA, Persona::WorkerB];

/// The issuer URL and the path that prefixes every route, built together.
#[derive(Debug, Clone)]
pub struct Issuer {
    url: String,
    path: String,
}

impl Issuer {
    /// The issuer of `realm` on the loopback listener at `port`.
    #[must_use]
    pub fn localhost(port: u16, realm: &str) -> Self {
        let path = format!("/realms/{realm}");
        let url = format!("https://localhost:{port}{path}");
        Self { url, path }
    }

    /// The issuer URL, as named by the discovery document and the tokens.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The path (`/realms/<realm>`) that prefixes every route.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// Answers the `IdP`'s routes for one issuer.
pub struct Server {
    issuer: Issuer,
    keys: Arc<Keys>,
    clients: Arc<Clients>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("issuer", &self.issuer.url())
            .finish_non_exhaustive()
    }
}

impl Server {
    /// A server for `issuer`, whose path prefixes every route.
    #[must_use]
    pub fn new(issuer: Issuer, keys: Arc<Keys>, clients: Arc<Clients>) -> Self {
        Self {
            issuer,
            keys,
            clients,
        }
    }

    /// Accept connections until the listener fails or the task is aborted;
    /// each connection is served on its own task until the client closes it.
    pub async fn run(self: Arc<Self>, listener: TcpListener, acceptor: TlsAcceptor) {
        while let Ok((tcp, _)) = listener.accept().await {
            let server = Arc::clone(&self);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // A failed handshake (a client without the CA) ends only that connection.
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    server.serve_connection(&mut tls).await;
                }
            });
        }
    }

    async fn serve_connection<S>(&self, stream: &mut S)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        while let Some(request) = Request::read(stream).await {
            let Reply::Answer(response) = self.respond(&request) else {
                Self::withhold(stream).await;
                return;
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    /// Reads and drops what the client sends, answering nothing, until it
    /// closes the connection or the read fails.
    async fn withhold<S: AsyncRead + Unpin>(stream: &mut S) {
        let mut buffer = [0_u8; 1024];
        while matches!(stream.read(&mut buffer).await, Ok(read) if read > 0) {}
    }

    fn respond(&self, request: &Request) -> Reply {
        let Some(route) = request.path.strip_prefix(self.issuer.path()) else {
            return Reply::Answer(Self::status_only("404 Not Found"));
        };
        match (route, request.method.as_str()) {
            (DISCOVERY_PATH, "GET") => Reply::Answer(Self::json_response(
                "200 OK",
                &json!({
                    "issuer": self.issuer.url(),
                    "jwks_uri": format!("{}{JWKS_PATH}", self.issuer.url()),
                    "token_endpoint": format!("{}{TOKEN_PATH}", self.issuer.url()),
                })
                .to_string(),
            )),
            (JWKS_PATH, "GET") => {
                Reply::Answer(Self::json_response("200 OK", &self.keys.jwks_json()))
            }
            (TOKEN_PATH, "POST") => self.token(request),
            (DISCOVERY_PATH | JWKS_PATH | TOKEN_PATH, _) => {
                Reply::Answer(Self::status_only("405 Method Not Allowed"))
            }
            _ => Reply::Answer(Self::status_only("404 Not Found")),
        }
    }

    /// The client-credentials grant with HTTP Basic client authentication.
    /// A stalled client's request is counted, then withheld.
    fn token(&self, request: &Request) -> Reply {
        let Some((client_id, secret)) = request.basic_credentials() else {
            return Reply::Answer(Self::invalid_client());
        };
        self.clients.record_request(&client_id);
        if self.clients.is_stalled(&client_id) {
            return Reply::Withhold;
        }
        Reply::Answer(self.client_credentials(request, &client_id, &secret))
    }

    /// The answer to a counted, not stalled, token request of `client_id`.
    fn client_credentials(&self, request: &Request, client_id: &str, secret: &str) -> String {
        let Some(worker) = WORKERS.into_iter().find(|worker| {
            worker.client_id() == Some(client_id) && worker.client_secret() == Some(secret)
        }) else {
            return Self::invalid_client();
        };
        if self.clients.is_refused(client_id) {
            return Self::invalid_client();
        }
        if !request.form_has("grant_type", "client_credentials") {
            return Self::json_response(
                "400 Bad Request",
                &json!({ "error": "unsupported_grant_type" }).to_string(),
            );
        }

        let lifetime = self.clients.token_lifetime();
        let issued_at = SystemTime::now();
        let claims = TestClaims::of(worker).expires_at(issued_at + lifetime);
        let access_token = self.keys.sign(self.issuer.url(), claims, issued_at);
        Self::json_response(
            "200 OK",
            &json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": lifetime.as_secs(),
            })
            .to_string(),
        )
    }

    /// RFC 6749 section 5.2: failed client authentication.
    fn invalid_client() -> String {
        Self::json_response(
            "401 Unauthorized",
            &json!({ "error": "invalid_client" }).to_string(),
        )
    }

    fn json_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn status_only(status: &str) -> String {
        format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n")
    }
}

/// What the server does with one request.
enum Reply {
    /// Write this response and read the next request.
    Answer(String),
    /// Answer nothing on this connection again.
    Withhold,
}

/// One HTTP/1.1 request: method, path without the query, headers, body.
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    /// Read the next request; `None` when the peer is gone or sends
    /// something this server does not parse.
    async fn read<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Self> {
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.ok()? == 0 || head.len() > MAX_HEAD_BYTES {
                return None;
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).ok()?;
        let mut lines = head.split("\r\n");
        let mut request_line = lines.next()?.split(' ');
        let method = request_line.next()?.to_owned();
        let target = request_line.next()?;
        let path = target.split('?').next().unwrap_or(target).to_owned();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();

        let mut request = Self {
            method,
            path,
            headers,
            body: Vec::new(),
        };
        let length = match request.header("content-length") {
            Some(length) => length.parse::<usize>().ok()?,
            None => 0,
        };
        if length > MAX_BODY_BYTES {
            return None;
        }
        request.body = vec![0_u8; length];
        stream.read_exact(&mut request.body).await.ok()?;
        Some(request)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }

    /// `(client_id, client_secret)` from an `Authorization: Basic` header.
    fn basic_credentials(&self) -> Option<(String, String)> {
        let encoded = self.header("authorization")?.strip_prefix("Basic ")?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        let (client_id, secret) = decoded.split_once(':')?;
        Some((client_id.to_owned(), secret.to_owned()))
    }

    /// Whether the form body holds `name=value`.
    fn form_has(&self, name: &str, value: &str) -> bool {
        std::str::from_utf8(&self.body).is_ok_and(|form| {
            form.split('&')
                .filter_map(|pair| pair.split_once('='))
                .any(|pair| pair == (name, value))
        })
    }
}

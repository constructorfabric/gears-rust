//! `TestIdp`: the provider a test starts, mints tokens from and configures.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::claims::TestClaims;
use crate::clients::Clients;
use crate::keys::Keys;
use crate::pki::Pki;
use crate::server::{Issuer, Server};

/// An `OpenID` provider over HTTPS for local tests: discovery, JWKS and a
/// client-credentials token endpoint, with tokens minted for the example's
/// personas.
///
/// Each one has its own private CA, TLS certificate and ES256 keys, all in
/// memory. Dropping it stops accepting connections; a connection already
/// open is served until the client closes it.
pub struct TestIdp {
    issuer: String,
    port: u16,
    ca_pem: String,
    keys: Arc<Keys>,
    clients: Arc<Clients>,
    listener: JoinHandle<()>,
}

impl std::fmt::Debug for TestIdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestIdp")
            .field("issuer", &self.issuer)
            .field("clients", &self.clients)
            .finish_non_exhaustive()
    }
}

impl Drop for TestIdp {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl TestIdp {
    /// Start a provider on `https://localhost:<ephemeral port>/realms/<realm>`.
    ///
    /// # Panics
    ///
    /// Panics if `realm` is empty or holds anything but ASCII letters,
    /// digits, `-` and `_`, or if the keys, certificates or loopback
    /// listener cannot be set up.
    pub async fn spawn(realm: &str) -> Self {
        assert!(
            !realm.is_empty()
                && realm
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "a realm is a non-empty path segment of ASCII letters, digits, '-' and '_'"
        );
        let pki = Pki::generate();
        let acceptor = pki.acceptor();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|error| panic!("bind the IdP listener: {error}"));
        let port = listener
            .local_addr()
            .unwrap_or_else(|error| panic!("the IdP listener address: {error}"))
            .port();
        let issuer = Issuer::localhost(port, realm);
        let keys = Arc::new(Keys::generate());
        let clients = Arc::new(Clients::empty());
        let server = Arc::new(Server::new(
            issuer.clone(),
            Arc::clone(&keys),
            Arc::clone(&clients),
        ));
        let listener = tokio::spawn(server.run(listener, acceptor));

        Self {
            issuer: issuer.url().to_owned(),
            port,
            ca_pem: pki.ca_pem().to_owned(),
            keys,
            clients,
            listener,
        }
    }

    /// The issuer URL; the discovery document names the same issuer.
    #[must_use]
    pub fn issuer(&self) -> String {
        self.issuer.clone()
    }

    /// Write the CA certificate as a PEM file into `dir` and return its path,
    /// for `http_client.custom_ca_certificate_paths`.
    ///
    /// This is the only file the `IdP` writes; the caller owns `dir` and
    /// removes it (a `tempfile::TempDir`, for example).
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be written.
    #[must_use]
    pub fn write_ca_bundle(&self, dir: &Path) -> PathBuf {
        let path = dir.join(format!("test-idp-{}-ca.pem", self.port));
        std::fs::write(&path, &self.ca_pem)
            .unwrap_or_else(|error| panic!("write the CA bundle {}: {error}", path.display()));
        path
    }

    /// A JWT for `claims`, issued now by this provider.
    ///
    /// # Panics
    ///
    /// Panics if the token cannot be signed.
    #[must_use]
    pub fn token(&self, claims: TestClaims) -> String {
        self.keys.sign(&self.issuer, claims, SystemTime::now())
    }

    /// Token requests whose HTTP Basic credentials named `client_id`,
    /// accepted or refused.
    #[must_use]
    pub fn client_credentials_requests(&self, client_id: &str) -> usize {
        self.clients.requests(client_id)
    }

    /// Set `expires_in`, and `exp - iat`, of the worker tokens issued from
    /// now on, in whole seconds (default 300 s).
    pub fn set_client_token_lifetime(&self, lifetime: Duration) {
        self.clients.set_token_lifetime(lifetime);
    }

    /// Answer 401 to every later token request of `client_id`.
    pub fn refuse_client(&self, client_id: &str) {
        self.clients.refuse(client_id);
    }

    /// Answer every later token request of `client_id` again, as before
    /// [`Self::refuse_client`].
    pub fn accept_client(&self, client_id: &str) {
        self.clients.accept(client_id);
    }

    /// Count every later token request of `client_id` and never answer it:
    /// the connection stays open, unanswered, until the client closes it.
    /// Other clients' requests are still answered.
    pub fn stall_client(&self, client_id: &str) {
        self.clients.stall(client_id);
    }
}

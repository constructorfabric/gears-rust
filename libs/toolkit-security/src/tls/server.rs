//! Server-side TLS from a bundle (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! [`ServerTls`] builds one `rustls::ServerConfig` per bundle generation, so
//! the server identity and the trust set for client certificates always come
//! from one snapshot of the bundle's files. Each new handshake takes the
//! config of the current generation; established connections keep the one
//! they were made with. The bundle's reloader ([`TlsBundle::watch`]) is the
//! only thing that re-reads files.
//!
//! A listener that asks for client certificates does not resume sessions, so
//! the client certificate is verified on every connection.
//!
//! The shape of a listener's `tls` block ([`ListenerTlsConfig`]) is shared by
//! every inter-process listener: `oop_http.tls`, api-gateway's
//! `internal_tls` and grpc-hub's `tls`.

use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::{
    ClientHello, NoServerSessionStorage, ResolvesServerCert, WebPkiClientVerifier,
};
use rustls::sign::CertifiedKey;
use serde::{Deserialize, Serialize};

use super::bundle::{TlsBundle, TlsMaterial, TlsMinVersion};

/// Whether a TLS listener asks for client certificates (`client_auth`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuth {
    /// Server TLS only; callers are anonymous at the TLS layer (default).
    #[default]
    None,
    /// A client certificate is verified against the bundle's `ca` when one is
    /// presented; a connection without one is accepted. For the rollout.
    Optional,
    /// A connection without a certificate that chains to the bundle's `ca` is
    /// refused during the handshake.
    Required,
}

impl fmt::Display for ClientAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Optional => "optional",
            Self::Required => "required",
        })
    }
}

/// The `tls` block of an inter-process listener.
///
/// ```yaml
/// tls:
///   bundle: internal          # a name from tls.bundles
///   client_auth: required     # none (default) | optional | required
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerTlsConfig {
    /// The bundle that holds the server identity and, for `client_auth`, the
    /// trust set for client certificates.
    pub bundle: String,
    /// Whether client certificates are asked for.
    #[serde(default)]
    pub client_auth: ClientAuth,
}

/// Why a server TLS config cannot be built from a bundle. Messages name the
/// bundle, never key material.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServerTlsError {
    /// A `fips` build has no installed crypto provider to serve TLS with.
    #[error("TLS bundle `{bundle}`: {source}")]
    NoCryptoProvider {
        /// Bundle name.
        bundle: String,
        /// How to install one.
        #[source]
        source: super::NoCryptoProvider,
    },
    /// A `fips` build has an installed crypto provider, and the bundle was
    /// loaded with another one ([`TlsBundle::load_with`]).
    #[error(
        "TLS bundle `{bundle}` was not loaded with the installed rustls CryptoProvider; under \
         --features fips load it with TlsBundle::load"
    )]
    OtherCryptoProvider {
        /// Bundle name.
        bundle: String,
    },
    /// The bundle has no `certificate`/`private_key`.
    #[error(
        "TLS bundle `{bundle}` has no `certificate` and `private_key`; a TLS listener needs \
         a server identity"
    )]
    NoIdentity {
        /// Bundle name.
        bundle: String,
    },
    /// `client_auth` asks for client certificates and the bundle has no `ca`.
    #[error(
        "`client_auth: {client_auth}` verifies client certificates against the bundle's `ca`, \
         and TLS bundle `{bundle}` has none"
    )]
    NoCa {
        /// Bundle name.
        bundle: String,
        /// The configured mode.
        client_auth: ClientAuth,
    },
    /// The provider cannot build a server config from the material.
    #[error("TLS bundle `{bundle}`: cannot build a TLS server config: {reason}")]
    Build {
        /// Bundle name.
        bundle: String,
        /// What failed.
        reason: String,
    },
}

/// The server TLS of one listener, following a bundle. Share as
/// `Arc<ServerTls>`.
pub struct ServerTls {
    bundle: Arc<TlsBundle>,
    client_auth: ClientAuth,
    alpn: Vec<Vec<u8>>,
    current: Mutex<Current>,
    #[cfg(test)]
    test_hooks: TestHooks,
}

/// The config in use and the generation it was built from.
struct Current {
    generation: u64,
    config: Arc<rustls::ServerConfig>,
    /// A newer generation whose config could not be built: logged and
    /// counted once, and not built again. `config` stays in use until a later
    /// generation builds.
    failed: Option<u64>,
}

impl fmt::Debug for ServerTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerTls")
            .field("bundle", &self.bundle.name())
            .field("client_auth", &self.client_auth)
            .field("alpn", &self.alpn.len())
            .finish_non_exhaustive()
    }
}

impl ServerTls {
    /// Server TLS from `bundle` with `client_auth`, offering the ALPN
    /// protocols `alpn` (most preferred first; empty offers none).
    ///
    /// Every config is built with the bundle's provider. In a `fips` build
    /// that must be the installed one, which [`TlsBundle::load`] ensures.
    ///
    /// # Errors
    /// In a `fips` build no provider is installed, or the bundle was loaded
    /// with another one; otherwise see [`Self::with_bundle_provider`].
    pub fn new(
        bundle: Arc<TlsBundle>,
        client_auth: ClientAuth,
        alpn: Vec<Vec<u8>>,
    ) -> Result<Self, ServerTlsError> {
        if cfg!(feature = "fips") {
            require_installed_provider(&bundle)?;
        }
        Self::with_bundle_provider(bundle, client_auth, alpn)
    }

    /// [`Self::new`] with whatever provider `bundle` was loaded with, the
    /// installed one or not, in a `fips` build too.
    ///
    /// For tests and other callers that control the provider themselves, with
    /// [`TlsBundle::load_with`]. Everything else calls [`Self::new`].
    ///
    /// # Errors
    /// The bundle has no identity, `client_auth` is `optional` or `required`
    /// and the bundle has no `ca`, or the provider cannot build a server
    /// config (including the FIPS checks of a `fips` build).
    pub fn with_bundle_provider(
        bundle: Arc<TlsBundle>,
        client_auth: ClientAuth,
        alpn: Vec<Vec<u8>>,
    ) -> Result<Self, ServerTlsError> {
        if !bundle.has_identity() {
            return Err(ServerTlsError::NoIdentity {
                bundle: bundle.name().to_owned(),
            });
        }
        if client_auth != ClientAuth::None && !bundle.has_ca() {
            return Err(ServerTlsError::NoCa {
                bundle: bundle.name().to_owned(),
                client_auth,
            });
        }
        let material = bundle.current();
        let config = build_server_config(&bundle, &material, client_auth, &alpn)?;
        Ok(Self {
            client_auth,
            alpn,
            current: Mutex::new(Current {
                generation: material.generation(),
                config,
                failed: None,
            }),
            bundle,
            #[cfg(test)]
            test_hooks: TestHooks::default(),
        })
    }

    /// The bundle this listener serves from.
    #[must_use]
    pub fn bundle(&self) -> &Arc<TlsBundle> {
        &self.bundle
    }

    /// The configured `client_auth`.
    #[must_use]
    pub fn client_auth(&self) -> ClientAuth {
        self.client_auth
    }

    /// Whether the config in use reports `fips()`.
    #[must_use]
    pub fn fips(&self) -> bool {
        self.config().fips()
    }

    /// The config for a new handshake: the one of the bundle's current
    /// generation, built once, on the first handshake that sees it.
    ///
    /// If the config of a new generation cannot be built, new handshakes keep
    /// the previous one; the failure is logged and counted on the bundle once,
    /// and that generation is not built again: the next reload of the bundle
    /// brings the next attempt. The build runs outside the lock, so other
    /// handshakes are not held up by it.
    #[must_use]
    pub fn config(&self) -> Arc<rustls::ServerConfig> {
        let material = self.bundle.current();
        let generation = material.generation();
        {
            // Each field is replaced whole, so a poisoned lock still holds a
            // usable config.
            let current = self.lock_current();
            if current.generation >= generation || current.failed == Some(generation) {
                return Arc::clone(&current.config);
            }
        }
        let built = self.build(&material);
        let mut current = self.lock_current();
        // Another handshake may have settled this generation meanwhile;
        // generations only grow.
        if current.generation >= generation || current.failed == Some(generation) {
            return Arc::clone(&current.config);
        }
        match built {
            Ok(config) => {
                current.config = config;
                current.generation = generation;
                current.failed = None;
            }
            Err(err) => {
                current.failed = Some(generation);
                self.bundle.record_failure();
                tracing::error!(
                    bundle = self.bundle.name(),
                    generation,
                    error = %err,
                    "cannot build a TLS server config for the reloaded bundle; \
                     new handshakes keep the previous material until the next reload"
                );
            }
        }
        Arc::clone(&current.config)
    }

    fn lock_current(&self) -> std::sync::MutexGuard<'_, Current> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn build(&self, material: &TlsMaterial) -> Result<Arc<rustls::ServerConfig>, ServerTlsError> {
        #[cfg(test)]
        {
            self.test_hooks
                .builds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self
                .test_hooks
                .fail
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(ServerTlsError::Build {
                    bundle: self.bundle.name().to_owned(),
                    reason: "injected by a test".to_owned(),
                });
            }
        }
        build_server_config(&self.bundle, material, self.client_auth, &self.alpn)
    }
}

/// Lets unit tests count config builds and make them fail.
#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    builds: std::sync::atomic::AtomicU64,
    fail: std::sync::atomic::AtomicBool,
}

/// Serves one fixed identity.
#[derive(Debug)]
struct FixedIdentity(Arc<CertifiedKey>);

impl ResolvesServerCert for FixedIdentity {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

/// Refuse a bundle that was not loaded with the installed provider.
fn require_installed_provider(bundle: &TlsBundle) -> Result<(), ServerTlsError> {
    let installed = super::tls_provider().map_err(|source| ServerTlsError::NoCryptoProvider {
        bundle: bundle.name().to_owned(),
        source,
    })?;
    if Arc::ptr_eq(&installed, bundle.provider()) {
        Ok(())
    } else {
        Err(ServerTlsError::OtherCryptoProvider {
            bundle: bundle.name().to_owned(),
        })
    }
}

fn build_server_config(
    bundle: &TlsBundle,
    material: &TlsMaterial,
    client_auth: ClientAuth,
    alpn: &[Vec<u8>],
) -> Result<Arc<rustls::ServerConfig>, ServerTlsError> {
    let fail = |reason: String| ServerTlsError::Build {
        bundle: bundle.name().to_owned(),
        reason,
    };
    let identity = material
        .identity()
        .ok_or_else(|| ServerTlsError::NoIdentity {
            bundle: bundle.name().to_owned(),
        })?;
    let provider = Arc::clone(bundle.provider());
    let versions: &[&'static rustls::SupportedProtocolVersion] = match bundle.spec().min_version {
        TlsMinVersion::Tls12 => &[&rustls::version::TLS13, &rustls::version::TLS12],
        TlsMinVersion::Tls13 => &[&rustls::version::TLS13],
    };
    let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(versions)
        .map_err(|e| fail(format!("unsupported protocol versions: {e}")))?;
    let builder = match client_auth {
        ClientAuth::None => builder.with_no_client_auth(),
        ClientAuth::Optional | ClientAuth::Required => {
            let trust = material.trust().ok_or_else(|| ServerTlsError::NoCa {
                bundle: bundle.name().to_owned(),
                client_auth,
            })?;
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::clone(trust), provider);
            let verifier = if client_auth == ClientAuth::Optional {
                verifier.allow_unauthenticated()
            } else {
                verifier
            };
            let verifier = verifier
                .build()
                .map_err(|e| fail(format!("cannot build the client certificate verifier: {e}")))?;
            builder.with_client_cert_verifier(verifier)
        }
    };
    let mut config = builder.with_cert_resolver(Arc::new(FixedIdentity(Arc::clone(identity))));
    config.alpn_protocols = alpn.to_vec();
    if client_auth != ClientAuth::None {
        disable_resumption(&mut config);
    }
    #[cfg(feature = "fips")]
    apply_fips_hardening(&mut config).map_err(fail)?;
    Ok(Arc::new(config))
}

/// Make every handshake a full one. On resumption rustls restores the client
/// chain stored with the session and does not run the verifier again, so a
/// client could keep reconnecting after its certificate expired. ADR-0013 has
/// no revocation lists and relies on short certificate lifetimes instead.
fn disable_resumption(config: &mut rustls::ServerConfig) {
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    // The third way to resume, a `ticketer`, is off in rustls unless set, and
    // nothing here sets it (asserted by a test).
}

/// The server-side counterpart of `toolkit-http`'s client hardening
/// (`cpt-toolkit-fips-fr-inbound-tls`, `cpt-toolkit-fips-fr-tls12-ems`):
/// require the extended master secret, then refuse a config that does not
/// report `fips()`.
#[cfg(feature = "fips")]
fn apply_fips_hardening(config: &mut rustls::ServerConfig) -> Result<(), String> {
    config.require_ems = true;
    if config.fips() {
        Ok(())
    } else {
        Err(
            "the TLS ServerConfig does not report FIPS after enabling require_ems; is the \
             FIPS crypto provider installed (init_crypto_provider)?"
                .to_owned(),
        )
    }
}

/// The verified certificate chain a client presented on a TLS connection,
/// leaf first. A server keeps it as a request extension for every request of
/// the connection; nothing uses it for authorization yet (ADR-0013 "Relation
/// to the auth planes"; certificate-derived identity is ADR-0006's SPIFFE
/// phase). Absent when the client presented no certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerCertificates(Arc<[CertificateDer<'static>]>);

impl PeerCertificates {
    /// The chain of a completed handshake, or `None` when the client
    /// presented no certificate.
    #[must_use]
    pub fn from_connection(connection: &rustls::ServerConnection) -> Option<Self> {
        connection
            .peer_certificates()
            .filter(|chain| !chain.is_empty())
            .map(|chain| Self(chain.into()))
    }

    /// The chain, leaf first.
    #[must_use]
    pub fn chain(&self) -> &[CertificateDer<'static>] {
        &self.0
    }

    /// The client's leaf certificate.
    #[must_use]
    pub fn leaf(&self) -> &CertificateDer<'static> {
        &self.0[0]
    }
}

impl TlsMaterial {
    /// Whether the leaf certificate is valid for `host`, as a TLS client
    /// that dials `host` checks it: a DNS name (wildcards as in RFC 6125) or
    /// an IP address, optionally in brackets. `false` without an identity.
    #[must_use]
    pub fn leaf_matches_host(&self, host: &str) -> bool {
        let Some(leaf) = self.identity().and_then(|key| key.cert.first()) else {
            return false;
        };
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let name = match host.parse::<IpAddr>() {
            Ok(ip) => ServerName::IpAddress(ip.into()),
            Err(_) => match ServerName::try_from(host) {
                Ok(name) => name,
                Err(_) => return false,
            },
        };
        rustls::server::ParsedCertificate::try_from(leaf)
            .is_ok_and(|cert| rustls::client::verify_server_name(&cert, &name).is_ok())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "server_tests.rs"]
mod server_tests;

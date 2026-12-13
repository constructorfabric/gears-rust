//! The destination TLS connector: plaintext policy per connection, and the
//! `rustls::ClientConfig` of a reloadable TLS bundle (ADR-0013).
//!
//! With a bundle, one `ClientConfig` (and `HttpsConnector`) is built per
//! bundle generation, through the same funnel as at start-up
//! ([`tls::build_client_config_with`]), so FIPS hardening applies to every
//! reload. Each new connection takes the connector of the current generation:
//! identity and trust always come from one snapshot. Open connections keep
//! the config they were made with.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use http::Uri;
use hyper_rustls::{HttpsConnector, MaybeHttpsStream};
use toolkit_security::tls::{TlsBundle, TlsMaterial, TlsMinVersion};
use tower::{BoxError, Service, ServiceExt};

use crate::config::{TlsVersion, TransportSecurity};
use crate::connector::{ProxyConnector, ProxyStream};
use crate::error::HttpError;
use crate::tls::{self, Identity, TlsConfigError};

type Https = HttpsConnector<ProxyConnector>;

/// Connector for destinations; see the module docs.
#[derive(Clone)]
pub struct TlsConnector {
    inner: Arc<Inner>,
}

struct Inner {
    transport: TransportSecurity,
    source: Source,
}

enum Source {
    /// One config for the client's lifetime.
    Fixed(Https),
    /// A config per bundle generation.
    Bundle(BundleSource),
}

struct BundleSource {
    bundle: Arc<TlsBundle>,
    tcp: ProxyConnector,
    allow_http: bool,
    min_version: TlsVersion,
    /// Trust for a bundle without `ca`; `None` when the bundle has one.
    fallback_roots: Option<rustls::RootCertStore>,
    /// The connector of the generation in `.0`.
    current: Mutex<(u64, Https)>,
}

impl TlsConnector {
    /// A connector with one fixed `client_config`.
    pub fn fixed(
        tcp: ProxyConnector,
        client_config: rustls::ClientConfig,
        transport: TransportSecurity,
    ) -> Self {
        let allow_http = transport != TransportSecurity::TlsOnly;
        Self {
            inner: Arc::new(Inner {
                transport,
                source: Source::Fixed(https(tcp, client_config, allow_http)),
            }),
        }
    }

    /// A connector that follows `bundle`. `fallback_roots` is the trust set
    /// when the bundle has no `ca`.
    ///
    /// # Errors
    /// The config for the bundle's current material cannot be built.
    pub fn for_bundle(
        tcp: ProxyConnector,
        bundle: Arc<TlsBundle>,
        min_version: TlsVersion,
        fallback_roots: Option<rustls::RootCertStore>,
        transport: TransportSecurity,
    ) -> Result<Self, HttpError> {
        let allow_http = transport != TransportSecurity::TlsOnly;
        let min_version = stricter(min_version, bundle.spec().min_version);
        let material = bundle.current();
        let config = bundle_config(&material, fallback_roots.as_ref(), min_version)
            .map_err(|e| HttpError::Tls(Box::new(e)))?;
        let connector = https(tcp.clone(), config, allow_http);
        Ok(Self {
            inner: Arc::new(Inner {
                transport,
                source: Source::Bundle(BundleSource {
                    bundle,
                    tcp,
                    allow_http,
                    min_version,
                    fallback_roots,
                    current: Mutex::new((material.generation(), connector)),
                }),
            }),
        })
    }

    fn connector(&self) -> Https {
        match &self.inner.source {
            Source::Fixed(https) => https.clone(),
            Source::Bundle(source) => source.connector(),
        }
    }
}

impl BundleSource {
    /// The connector of the bundle's current generation, built on first use.
    fn connector(&self) -> Https {
        let material = self.bundle.current();
        // Each critical section is one assignment, so a poisoned lock still
        // holds a usable connector.
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if current.0 != material.generation() {
            match bundle_config(&material, self.fallback_roots.as_ref(), self.min_version) {
                Ok(config) => {
                    current.1 = https(self.tcp.clone(), config, self.allow_http);
                }
                Err(err) => tracing::error!(
                    bundle = self.bundle.name(),
                    generation = material.generation(),
                    error = %err,
                    "cannot build a TLS client config for the reloaded bundle; \
                     new connections keep the previous material"
                ),
            }
            // Either way, do not retry on every connection.
            current.0 = material.generation();
        }
        current.1.clone()
    }
}

impl Service<Uri> for TlsConnector {
    type Response = MaybeHttpsStream<ProxyStream>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Each call drives its own connector clone with `oneshot`.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        if dst.scheme_str() == Some("http")
            && !self
                .inner
                .transport
                .allows_plaintext_to(dst.host().unwrap_or_default())
        {
            let err = HttpError::InvalidScheme {
                scheme: "http".to_owned(),
                reason: plaintext_refusal(self.inner.transport).to_owned(),
            };
            return Box::pin(async move { Err(BoxError::from(err)) });
        }
        let connector = self.connector();
        Box::pin(async move { connector.oneshot(dst).await })
    }
}

/// Why an `http://` destination is refused under `transport`.
pub fn plaintext_refusal(transport: TransportSecurity) -> &'static str {
    match transport {
        TransportSecurity::TlsOnlyExceptLoopback => {
            "HTTPS required; plaintext is allowed only to a loopback IP literal \
             (transport security is TlsOnlyExceptLoopback)"
        }
        _ => "HTTPS required (transport security is TlsOnly)",
    }
}

fn https(tcp: ProxyConnector, config: rustls::ClientConfig, allow_http: bool) -> Https {
    let builder = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(config);
    if allow_http {
        builder
            .https_or_http()
            .enable_all_versions()
            .wrap_connector(tcp)
    } else {
        builder
            .https_only()
            .enable_all_versions()
            .wrap_connector(tcp)
    }
}

/// The client config for one bundle snapshot: its `ca` replaces every other
/// root, its identity is presented when the server asks for one.
fn bundle_config(
    material: &TlsMaterial,
    fallback_roots: Option<&rustls::RootCertStore>,
    min_version: TlsVersion,
) -> Result<rustls::ClientConfig, TlsConfigError> {
    let roots = match (material.trust(), fallback_roots) {
        (Some(trust), _) => trust.as_ref().clone(),
        (None, Some(fallback)) => fallback.clone(),
        (None, None) => {
            return Err(TlsConfigError::Other(
                "TLS bundle has no `ca` and no fallback root store".into(),
            ));
        }
    };
    let identity = match material.identity() {
        Some(key) => Identity::Certified(Arc::clone(key)),
        None => Identity::None,
    };
    tls::build_client_config_with(roots, min_version, identity)
}

fn stricter(a: TlsVersion, b: TlsMinVersion) -> TlsVersion {
    match (a, b) {
        (TlsVersion::Tls13, _) | (_, TlsMinVersion::Tls13) => TlsVersion::Tls13,
        _ => TlsVersion::Tls12,
    }
}

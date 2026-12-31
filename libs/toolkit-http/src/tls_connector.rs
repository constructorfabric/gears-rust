//! The destination TLS connector: plaintext policy per connection, and the
//! `rustls::ClientConfig` of a reloadable TLS bundle (ADR-0013).
//!
//! With a bundle, one `ClientConfig` (and `HttpsConnector`) is built per
//! bundle generation, through the same funnel as at start-up
//! ([`tls::build_client_config_with`]), so FIPS hardening applies to every
//! reload. Each new connection takes the connector of the current generation:
//! identity and trust always come from one snapshot. Open connections keep
//! the config they were made with, including idle pooled ones until the pool
//! idle timeout closes them (see [`HttpClientConfig::tls_bundle`]).
//!
//! [`HttpClientConfig::tls_bundle`]: crate::HttpClientConfig::tls_bundle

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
    Bundle(Box<BundleSource>),
}

struct BundleSource {
    bundle: Arc<TlsBundle>,
    tcp: ProxyConnector,
    allow_http: bool,
    min_version: TlsVersion,
    /// Trust for a bundle without `ca`; `None` when the bundle has one.
    fallback_roots: Option<rustls::RootCertStore>,
    current: Mutex<Current>,
    /// Lets unit tests count config builds.
    #[cfg(test)]
    builds: std::sync::atomic::AtomicU64,
}

/// The connector in use and the generation it was built from.
struct Current {
    generation: u64,
    https: Https,
    /// A newer generation whose config could not be built: logged and
    /// counted once, not built again.
    failed: Option<u64>,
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
        bundle.log_client_config(config.fips());
        let connector = https(tcp.clone(), config, allow_http);
        Ok(Self {
            inner: Arc::new(Inner {
                transport,
                source: Source::Bundle(Box::new(BundleSource {
                    bundle,
                    tcp,
                    allow_http,
                    min_version,
                    fallback_roots,
                    current: Mutex::new(Current {
                        generation: material.generation(),
                        https: connector,
                        failed: None,
                    }),
                    #[cfg(test)]
                    builds: std::sync::atomic::AtomicU64::new(0),
                })),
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
    /// The connector of the bundle's current generation, built once, on the
    /// first connection that sees it.
    fn connector(&self) -> Https {
        self.connector_for(&self.bundle.current())
    }

    /// [`Self::connector`] for a snapshot the caller took, which may be older
    /// than the one in use by now: the generation in use never goes back.
    ///
    /// A generation whose config cannot be built keeps the previous one; the
    /// failure is logged and counted on the bundle once, and that generation
    /// is not built again: the next reload brings the next attempt. (The
    /// bundle checks that a client config can be built before it publishes
    /// material, so this takes a failure of client-specific hardening.) The
    /// build runs outside the lock, which is held only to read and swap.
    fn connector_for(&self, material: &TlsMaterial) -> Https {
        let generation = material.generation();
        {
            let current = self.lock_current();
            if current.generation >= generation || current.failed == Some(generation) {
                return current.https.clone();
            }
        }
        #[cfg(test)]
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let built = bundle_config(material, self.fallback_roots.as_ref(), self.min_version);
        let mut current = self.lock_current();
        // Another connection may have settled this generation meanwhile;
        // generations only grow.
        if current.generation >= generation || current.failed == Some(generation) {
            return current.https.clone();
        }
        match built {
            Ok(config) => {
                current.https = https(self.tcp.clone(), config, self.allow_http);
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
                    "cannot build a TLS client config for the reloaded bundle; \
                     new connections keep the previous material until the next reload"
                );
            }
        }
        current.https.clone()
    }

    /// Each field is replaced whole, so a poisoned lock still holds a usable
    /// connector.
    fn lock_current(&self) -> std::sync::MutexGuard<'_, Current> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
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
        let host = dst.host().unwrap_or_default();
        if !self.inner.transport.allows_host(host) {
            let err = HttpError::InvalidScheme {
                scheme: dst.scheme_str().unwrap_or_default().to_owned(),
                reason: host_refusal(self.inner.transport).to_owned(),
            };
            return Box::pin(async move { Err(BoxError::from(err)) });
        }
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
        TransportSecurity::LoopbackOnly => host_refusal(transport),
        TransportSecurity::LoopbackTlsOnly => {
            "HTTPS required, and only to a loopback IP literal (transport security is \
             LoopbackTlsOnly: the secure profile with tls.between_processes none, for a client \
             that requires TLS)"
        }
        _ => "HTTPS required (transport security is TlsOnly)",
    }
}

/// Why a destination host is refused under `transport`, whatever the scheme.
pub fn host_refusal(transport: TransportSecurity) -> &'static str {
    match transport {
        TransportSecurity::LoopbackOnly => {
            "only a loopback IP literal may be dialled (transport security is LoopbackOnly: \
             the secure profile with tls.between_processes none); a host name, localhost \
             included, is refused"
        }
        TransportSecurity::LoopbackTlsOnly => {
            "only a loopback IP literal may be dialled, over https (transport security is \
             LoopbackTlsOnly: the secure profile with tls.between_processes none); a host name, \
             localhost included, is refused"
        }
        _ => "the destination host is refused by the transport security",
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
pub fn bundle_config(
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

pub fn stricter(a: TlsVersion, b: TlsMinVersion) -> TlsVersion {
    match (a, b) {
        (TlsVersion::Tls13, _) | (_, TlsMinVersion::Tls13) => TlsVersion::Tls13,
        _ => TlsVersion::Tls12,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_connector_tests.rs"]
mod tls_connector_tests;

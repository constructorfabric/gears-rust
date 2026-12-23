//! TLS connector for clients that run HTTP/2 themselves, such as tonic's gRPC
//! channel (ADR-0013, `cpt-cf-adr-encryption-between-processes`).
//!
//! [`H2TlsConnector`] dials `https` URIs only, over direct TCP (no outbound
//! proxy: inter-process gRPC is not routed through `HTTP_PROXY`), offers ALPN
//! `h2` alone, and builds its `rustls::ClientConfig` through the same funnel
//! as the REST client ([`crate::tls`]), so provider selection and FIPS
//! hardening are the same. With a TLS bundle, one config is built per bundle
//! generation: each new connection uses the current material, open
//! connections keep theirs.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use http::Uri;
use http::uri::Scheme;
use hyper_rustls::{HttpsConnector, MaybeHttpsStream};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use toolkit_security::tls::TlsBundle;
use tower::{BoxError, Service, ServiceExt};

use crate::config::{TlsConfig, TlsVersion};
use crate::error::HttpError;
use crate::tls::{self, TlsConfigError};
use crate::tls_connector::{bundle_config, stricter};

type Https = HttpsConnector<HttpConnector>;

/// TCP keepalive of the connections an [`H2TlsConnector`] opens.
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// An `https`-only, `h2`-only TLS connector; see the module docs.
///
/// A `tower::Service<Uri>` whose connections implement hyper's I/O traits,
/// for `tonic::transport::Endpoint::connect_with_connector`. Cheap to clone.
#[derive(Clone)]
pub struct H2TlsConnector {
    inner: Arc<Source>,
}

impl std::fmt::Debug for H2TlsConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bundle = match &*self.inner {
            Source::Fixed(_) => None,
            Source::Bundle(source) => Some(source.bundle.name().to_owned()),
        };
        f.debug_struct("H2TlsConnector")
            .field("bundle", &bundle)
            .finish_non_exhaustive()
    }
}

enum Source {
    /// One config for the connector's lifetime (no bundle).
    Fixed(Https),
    /// A config per bundle generation.
    Bundle(BundleSource),
}

struct BundleSource {
    bundle: Arc<TlsBundle>,
    tcp: HttpConnector,
    min_version: TlsVersion,
    /// Trust for a bundle without `ca`: the `WebPKI` roots, as for the REST
    /// client. `None` when the bundle has a `ca`.
    fallback_roots: Option<rustls::RootCertStore>,
    current: Mutex<Current>,
}

/// The connector in use and the generation it was built from.
struct Current {
    generation: u64,
    https: Https,
    /// A newer generation whose config could not be built: logged and
    /// counted once, not built again.
    failed: Option<u64>,
}

impl H2TlsConnector {
    /// A connector that verifies servers against `bundle`'s `ca` (the `WebPKI`
    /// roots when the bundle has none) and presents its certificate when a
    /// server asks for one. Without a bundle: the `WebPKI` roots and no client
    /// certificate. `connect_timeout` bounds the TCP connect.
    ///
    /// # Errors
    /// [`HttpError::Tls`] when the client config cannot be built from the
    /// bundle's current material (or, under `fips`, when no provider is
    /// installed or the config is not FIPS).
    pub fn new(
        bundle: Option<Arc<TlsBundle>>,
        connect_timeout: Option<Duration>,
    ) -> Result<Self, HttpError> {
        let tcp = tcp_connector(connect_timeout);
        let tls_error = |e: TlsConfigError| HttpError::Tls(Box::new(e));
        let source = match bundle {
            None => {
                let config =
                    tls::webpki_roots_client_config(&TlsConfig::default()).map_err(tls_error)?;
                Source::Fixed(h2_https(tcp, config))
            }
            Some(bundle) => {
                let min_version = stricter(TlsVersion::Tls12, bundle.spec().min_version);
                let fallback_roots = (!bundle.has_ca()).then(tls::webpki_root_store);
                let material = bundle.current();
                let config = bundle_config(&material, fallback_roots.as_ref(), min_version)
                    .map_err(tls_error)?;
                bundle.log_client_config(config.fips());
                Source::Bundle(BundleSource {
                    current: Mutex::new(Current {
                        generation: material.generation(),
                        https: h2_https(tcp.clone(), config),
                        failed: None,
                    }),
                    bundle,
                    tcp,
                    min_version,
                    fallback_roots,
                })
            }
        };
        Ok(Self {
            inner: Arc::new(source),
        })
    }

    fn connector(&self) -> Https {
        match &*self.inner {
            Source::Fixed(https) => https.clone(),
            Source::Bundle(source) => source.connector(),
        }
    }
}

impl BundleSource {
    /// The connector of the bundle's current generation, built once, on the
    /// first connection that sees it.
    ///
    /// A generation whose config cannot be built keeps the previous one; the
    /// failure is logged and counted on the bundle once, and that generation
    /// is not built again: the next reload brings the next attempt. The
    /// build runs outside the lock, which is held only to read and swap.
    fn connector(&self) -> Https {
        let material = self.bundle.current();
        let generation = material.generation();
        {
            let current = self.lock_current();
            if current.generation >= generation || current.failed == Some(generation) {
                return current.https.clone();
            }
        }
        let built = bundle_config(&material, self.fallback_roots.as_ref(), self.min_version);
        let mut current = self.lock_current();
        // Another connection may have settled this generation meanwhile;
        // generations only grow.
        if current.generation >= generation || current.failed == Some(generation) {
            return current.https.clone();
        }
        match built {
            Ok(config) => {
                current.https = h2_https(self.tcp.clone(), config);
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
                    "cannot build an HTTP/2 TLS client config for the reloaded bundle; \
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

impl Service<Uri> for H2TlsConnector {
    type Response = MaybeHttpsStream<TokioIo<TcpStream>>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Each call drives its own connector clone with `oneshot`.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        if dst.scheme() != Some(&Scheme::HTTPS) {
            let err = HttpError::InvalidScheme {
                scheme: dst.scheme_str().unwrap_or_default().to_owned(),
                reason: "the HTTP/2 TLS connector dials https endpoints only".to_owned(),
            };
            return Box::pin(async move { Err(BoxError::from(err)) });
        }
        let connector = self.connector();
        Box::pin(async move { connector.oneshot(dst).await })
    }
}

fn tcp_connector(connect_timeout: Option<Duration>) -> HttpConnector {
    let mut tcp = HttpConnector::new();
    // The TLS layer above owns the scheme check.
    tcp.enforce_http(false);
    tcp.set_nodelay(true);
    tcp.set_keepalive(Some(TCP_KEEPALIVE));
    tcp.set_connect_timeout(connect_timeout);
    tcp
}

/// `https` only, ALPN `h2` only.
fn h2_https(tcp: HttpConnector, config: rustls::ClientConfig) -> Https {
    hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_only()
        .enable_http2()
        .wrap_connector(tcp)
}

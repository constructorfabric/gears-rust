//! The broker the CLI talks to.

use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::time::{Duration, Instant};

use event_broker_sdk::EventBrokerError;
use event_broker_sdk::rest::{RestBroker, RestTls};
use toolkit_security::tls::{TlsBundle, TlsBundleSpec};
use url::{Host, Position, Url};

use crate::exit::{BrokerFailure, StderrLine};

/// A broker URL as given on the command line or in a context file, before it
/// is parsed. It can carry a user name and password, so `Debug` never shows
/// any part of it.
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(transparent)]
pub struct RawBrokerUrl(String);

impl RawBrokerUrl {
    /// The URL as given, for [`BrokerEndpoint::parse`].
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RawBrokerUrl {
    type Err = Infallible;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        Ok(Self(url.to_owned()))
    }
}

impl fmt::Debug for RawBrokerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RawBrokerUrl(<redacted>)")
    }
}

/// The name the CLI's TLS bundle carries in messages.
pub const TLS_BUNDLE: &str = "eventctl";

/// The broker's base URL: always an absolute `http` or `https` URL with a
/// host, and the TLS bundle its client uses, when the selected context sets
/// one.
#[derive(Clone, PartialEq, Eq)]
pub struct BrokerEndpoint {
    url: Url,
    // Boxed: the endpoint is a field of the CLI's error types.
    tls: Option<Box<TlsBundleSpec>>,
}

impl BrokerEndpoint {
    /// An endpoint at `url` (for example `http://127.0.0.1:8080`), with the
    /// `toolkit-http` TLS defaults.
    ///
    /// # Errors
    ///
    /// [`BrokerUrlError`] when `url` is not an absolute URL, or its scheme is
    /// neither `http` nor `https`. An `http` or `https` URL without a host
    /// does not parse.
    pub fn parse(url: &str) -> Result<Self, BrokerUrlError> {
        let url = Url::parse(url)?;
        match url.scheme() {
            "http" | "https" => Ok(Self { url, tls: None }),
            _ => Err(BrokerUrlError::NotHttp),
        }
    }

    /// This endpoint reached under `tls`: over `https` only, verified against
    /// the bundle's `ca` (the `WebPKI` roots without one), presenting its
    /// certificate when it has one. `None` keeps the defaults.
    #[must_use]
    pub fn with_tls(self, tls: Option<TlsBundleSpec>) -> Self {
        Self {
            tls: tls.map(Box::new),
            ..self
        }
    }

    /// The TLS bundle the client uses, when one is set.
    #[must_use]
    pub fn tls(&self) -> Option<&TlsBundleSpec> {
        self.tls.as_deref()
    }

    /// Whether the scheme is `https`.
    #[must_use]
    pub fn is_https(&self) -> bool {
        self.url.scheme() == "https"
    }

    /// The base URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// Whether the CLI refuses to send a credential to this endpoint: a
    /// clear-text one to a host that is neither a loopback address nor the
    /// name `localhost`, unless `allow_insecure_http` is set. The decision
    /// reads the URL's host literal only; no name is resolved, so any other
    /// name counts as remote.
    #[must_use]
    pub fn refuses_credential(&self, allow_insecure_http: bool) -> bool {
        if allow_insecure_http || self.url.scheme() != "http" {
            return false;
        }
        !Self::is_loopback(self.url.host().as_ref())
    }

    /// Whether `host` is a loopback address or the name `localhost`.
    fn is_loopback(host: Option<&Host<&str>>) -> bool {
        match host {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
            None => false,
        }
    }

    /// A REST client for this broker, under the endpoint's TLS bundle when it
    /// has one. Wire logging stays off: it prints request and response bodies.
    ///
    /// # Errors
    ///
    /// [`EventBrokerError::Transport`] if the bundle's files cannot be loaded,
    /// the bundle refuses the URL (plaintext `http`) or the HTTP client cannot
    /// be built.
    pub fn connect(&self) -> Result<RestBroker, EventBrokerError> {
        let broker = RestBroker::new(self.url())?;
        let Some(spec) = self.tls() else {
            return Ok(broker);
        };
        let bundle = TlsBundle::load(TLS_BUNDLE, spec.clone())
            .map_err(|error| EventBrokerError::Transport(format!("tls: {error}")))?;
        broker.with_tls(RestTls::bundle(bundle))
    }
}

// The URL can carry a user name and password, so `Display` shows `<redacted>`
// in their place, and it drops the query and fragment: an endpoint is a base
// URL, and its query and fragment are unvetted text a credential may have
// been pasted into: `http://<redacted>@127.0.0.1:8080/`.
impl fmt::Display for BrokerEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = &self.url;
        let userinfo = if url[Position::BeforeUsername..Position::AfterPassword].is_empty() {
            ""
        } else {
            "<redacted>@"
        };
        write!(
            f,
            "{}://{userinfo}{}",
            url.scheme(),
            &url[Position::BeforeHost..Position::AfterPath]
        )
    }
}

// The URL can carry a user name and password, so `Debug` never shows any part
// of it: `BrokerEndpoint("http://<redacted>@127.0.0.1:8080/")`.
impl fmt::Debug for BrokerEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BrokerEndpoint")
            .field(&self.to_string())
            .finish()
    }
}

/// Why a broker URL was refused. No variant quotes the URL, which can carry
/// a user name and password.
#[derive(Debug, thiserror::Error)]
pub enum BrokerUrlError {
    #[error("not an absolute URL: {0}")]
    NotAUrl(#[from] url::ParseError),
    #[error("the scheme is neither http nor https")]
    NotHttp,
}

/// One `--debug` stderr line per SDK call: the trait method, the broker's
/// host and port, the outcome and the elapsed time. It never names a header,
/// a token or a body.
#[derive(Debug, Clone)]
pub struct CallLog {
    on: bool,
    target: String,
}

impl CallLog {
    /// A log for the calls to `endpoint`, written when `on`.
    #[must_use]
    pub fn new(on: bool, endpoint: &BrokerEndpoint) -> Self {
        let url = &endpoint.url;
        let host = url.host_str().unwrap_or_default();
        // http and https always have a known default port.
        let port = url.port_or_known_default().unwrap_or_default();
        Self {
            on,
            target: format!("{host}:{port}"),
        }
    }

    /// Runs one SDK call to the broker and writes its one stderr line when
    /// the log is on. A refused call keeps its [`BrokerFailure`], so the
    /// caller's error and exit mapping does not change.
    ///
    /// # Errors
    ///
    /// [`BrokerFailure`] when the call was refused, after its line was
    /// written.
    pub async fn call<T>(
        &self,
        method: &'static str,
        call: impl Future<Output = Result<T, EventBrokerError>>,
    ) -> Result<T, BrokerFailure> {
        let started = Instant::now();
        let answered = call.await;
        let elapsed = started.elapsed();
        match answered {
            Ok(value) => {
                self.write(method, "ok", elapsed);
                Ok(value)
            }
            Err(error) => {
                let failure = BrokerFailure::from(error);
                self.write(method, &failure.outcome(), elapsed);
                Err(failure)
            }
        }
    }

    fn write(&self, method: &str, outcome: &str, elapsed: Duration) {
        if !self.on {
            return;
        }
        let line = Self::line(method, &self.target, outcome, elapsed);
        StderrLine::debug(&line).write();
    }

    /// The line's text, without the `eventctl debug: ` prefix
    /// [`StderrLine::debug`] writes.
    fn line(method: &str, target: &str, outcome: &str, elapsed: Duration) -> String {
        format!("{method} {target}: {outcome} in {}ms", elapsed.as_millis())
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;

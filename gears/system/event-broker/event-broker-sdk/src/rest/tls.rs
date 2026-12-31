//! The TLS policy of a [`RestBroker`](super::RestBroker) (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! [`RestBroker::new`](super::RestBroker::new) keeps the `toolkit-http`
//! defaults, so a standalone client behaves as before. A client inside a Gears
//! process passes the process's inter-process TLS settings with
//! [`RestTls::process`]; a client outside one (a CLI, a test harness) can
//! name its own trust and identity with [`RestTls::bundle`]. Either policy is
//! applied by [`RestBroker::with_tls`](super::RestBroker::with_tls), which
//! checks the broker URL against it before any request is sent.

use std::fmt;
use std::sync::Arc;

use toolkit_contract::runtime::tls::{
    BetweenProcesses, ClientTlsContext, TlsBundle, TlsRequirement,
};
use toolkit_http::{HttpClientBuilder, TransportSecurity};
use toolkit_security::tls::is_local_endpoint;

use crate::error::EventBrokerError;

/// How a [`RestBroker`](super::RestBroker) protects its connections.
///
/// Under [`RestTls::process`] and [`RestTls::bundle`] the client follows no
/// redirect: the broker's API never answers one, and a server-chosen
/// `Location` must not move the bearer or the client certificate to another
/// destination. The scheme and host checks of the transport run on the
/// request URL and again on every new connection.
#[derive(Clone, Default)]
pub struct RestTls(Policy);

#[derive(Clone, Default)]
enum Policy {
    /// The `toolkit-http` defaults: `https` against the `WebPKI` roots, and
    /// plaintext `http` unless the build is FIPS.
    #[default]
    Default,
    /// The process's inter-process TLS settings.
    Process(ClientTlsContext),
    /// A caller-chosen bundle, over `https` only.
    Bundle(Arc<TlsBundle>),
}

impl fmt::Debug for RestTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Policy::Default => f.write_str("RestTls::Default"),
            Policy::Process(tls) => f.debug_tuple("RestTls::Process").field(tls).finish(),
            Policy::Bundle(bundle) => f
                .debug_tuple("RestTls::Bundle")
                .field(&bundle.name())
                .finish(),
        }
    }
}

impl RestTls {
    /// The process's inter-process TLS settings (`tls.*` of the process
    /// configuration), as `GearCtx::client_tls` returns them:
    ///
    /// - `native`: `https` with the default client bundle
    ///   (`tls.client.bundle`), whose `ca` is the trust set and whose
    ///   certificate is the client identity; plaintext only to a loopback IP
    ///   literal, never to a host name such as `localhost`, and in a FIPS
    ///   build not even there (TLS to every endpoint, loopback included). The
    ///   bundle must exist and have a `ca`, and under the secure profile also
    ///   an identity.
    /// - `mesh`: plaintext to the local proxy is allowed.
    /// - `none`: the build default (`https` only in a FIPS build); under the
    ///   secure profile only a loopback IP literal may be dialled.
    ///
    /// The client shares the bundle with the process, so a reloaded
    /// certificate or trust set applies to every new connection. To use
    /// another defined bundle, pass `tls.with_default_bundle(Some(name))`.
    #[must_use]
    pub fn process(tls: ClientTlsContext) -> Self {
        Self(Policy::Process(tls))
    }

    /// `https` only, verified against `bundle`'s `ca` (the `WebPKI` roots
    /// without one), presenting its certificate when it has one. A bundle
    /// whose files are reloaded applies to every new connection.
    #[must_use]
    pub fn bundle(bundle: Arc<TlsBundle>) -> Self {
        Self(Policy::Bundle(bundle))
    }

    /// Refuses a broker URL this policy can never reach, before any client
    /// sends a request to it. The standalone default checks nothing here; its
    /// transport still checks each request.
    ///
    /// The message never quotes the URL, which can carry a user name and
    /// password.
    pub(crate) fn check_endpoint(&self, base_url: &str) -> Result<(), EventBrokerError> {
        let refuse = |reason: String| EventBrokerError::Transport(format!("broker URL: {reason}"));
        let scheme = Scheme::of(base_url);
        match &self.0 {
            Policy::Default => Ok(()),
            Policy::Bundle(bundle) => match scheme {
                Scheme::Https => Ok(()),
                Scheme::Http => Err(refuse(format!(
                    "TLS bundle `{}` is set, so the broker must be dialled over https",
                    bundle.name()
                ))),
                Scheme::Other => Err(refuse(Scheme::OTHER.to_owned())),
            },
            Policy::Process(tls) => {
                if scheme == Scheme::Other {
                    return Err(refuse(Scheme::OTHER.to_owned()));
                }
                let local = is_local_endpoint(base_url);
                if tls.local_only() && !local {
                    return Err(refuse(
                        "the secure profile (tls.secure_profile) with tls.between_processes \
                         none allows only a loopback IP literal (a host name, localhost \
                         included, gets no exemption)"
                            .to_owned(),
                    ));
                }
                if scheme == Scheme::Http {
                    match tls.requirement(None) {
                        TlsRequirement::RequiredExceptLocal if !local => {
                            return Err(refuse(format!(
                                "tls.between_processes is {}, so the broker must be dialled \
                                 over https, or in plaintext only at a loopback IP literal \
                                 (a host name, localhost included, gets no exemption)",
                                BetweenProcesses::Native
                            )));
                        }
                        // With no `require_tls` of its own, only the FIPS-build
                        // default makes TLS required here, under `native` or `none`.
                        TlsRequirement::Required if tls.mode() == BetweenProcesses::Native => {
                            return Err(refuse(format!(
                                "tls.between_processes is {} and this FIPS build requires TLS \
                                 by default, so the broker must be dialled over https (no \
                                 plaintext exemption, loopback included)",
                                BetweenProcesses::Native
                            )));
                        }
                        TlsRequirement::Required => {
                            return Err(refuse(
                                "this FIPS build requires TLS by default, so the broker must be \
                                 dialled over https (loopback included)"
                                    .to_owned(),
                            ));
                        }
                        _ => {}
                    }
                }
                tls.check_client(None, None)
                    .map_err(|reason| refuse(format!("event broker client: {reason}")))
            }
        }
    }

    /// Applies this policy to `builder`: the bundle, the transport security
    /// and, for any policy but the default, no redirects.
    pub(crate) fn configure(&self, builder: HttpClientBuilder) -> HttpClientBuilder {
        match &self.0 {
            Policy::Default => builder,
            Policy::Process(tls) => tls.configure_http_client(builder).no_redirects(),
            Policy::Bundle(bundle) => builder
                .tls_bundle(Arc::clone(bundle))
                .transport(TransportSecurity::TlsOnly)
                .no_redirects(),
        }
    }
}

/// The scheme of a broker URL, compared without case.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Http,
    Https,
    Other,
}

impl Scheme {
    const OTHER: &'static str = "the scheme is neither http nor https";

    fn of(url: &str) -> Self {
        match url.split_once("://").map(|(scheme, _)| scheme) {
            Some(scheme) if scheme.eq_ignore_ascii_case("https") => Self::Https,
            Some(scheme) if scheme.eq_ignore_ascii_case("http") => Self::Http,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;

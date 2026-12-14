//! The process's TLS settings for inter-process clients (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! [`ClientTlsContext`] carries the inter-process protection mode, the loaded
//! TLS bundles and the default client bundle (`tls.client.bundle`). The
//! runtime threads it onto every [`ClientTuning`](crate::wiring::ClientTuning)
//! it wires, like the platform credential; the tuning then resolves its
//! bundle and its TLS requirement from it.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

pub use toolkit_security::tls::{BetweenProcesses, TlsBundle};

/// What a client gets from the process TLS settings: its bundle and whether
/// TLS is required, with or without the loopback exemption.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsRequirement {
    /// Plaintext is allowed.
    Optional,
    /// TLS is required for every endpoint.
    Required,
    /// TLS is required except to a loopback IP literal, a UDS or a named pipe
    /// (`native` mode, ADR-0013 "Exemptions").
    RequiredExceptLocal,
    /// Only a loopback IP literal, a UDS or a named pipe may be dialled, in
    /// plaintext or over TLS; every other endpoint is refused (the secure
    /// profile with mode `none`, ADR-0013 "Secure installation profile").
    LocalOnly,
}

/// The inter-process TLS settings of this process. Cheap to clone.
#[derive(Clone, Default)]
pub struct ClientTlsContext {
    mode: BetweenProcesses,
    bundles: Arc<BTreeMap<String, Arc<TlsBundle>>>,
    default_bundle: Option<Arc<TlsBundle>>,
    secure_profile: bool,
}

impl fmt::Debug for ClientTlsContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientTlsContext")
            .field("mode", &self.mode)
            .field("bundles", &self.bundles.keys().collect::<Vec<_>>())
            .field(
                "default_bundle",
                &self.default_bundle.as_ref().map(|b| b.name()),
            )
            .field("secure_profile", &self.secure_profile)
            .finish()
    }
}

impl ClientTlsContext {
    /// Settings for `mode`, with `bundles` by name and `default_bundle` (the
    /// name in `tls.client.bundle`) as the bundle of every client that names
    /// none.
    ///
    /// # Errors
    /// `default_bundle` names no bundle in `bundles`.
    pub fn new(
        mode: BetweenProcesses,
        bundles: BTreeMap<String, Arc<TlsBundle>>,
        default_bundle: Option<&str>,
    ) -> Result<Self, String> {
        let default_bundle = default_bundle
            .map(|name| {
                bundles.get(name).cloned().ok_or_else(|| {
                    format!("tls.client.bundle: TLS bundle `{name}` is not defined in tls.bundles")
                })
            })
            .transpose()?;
        Ok(Self {
            mode,
            bundles: Arc::new(bundles),
            default_bundle,
            secure_profile: false,
        })
    }

    /// These settings with the bundle named `name` as the default one: the view
    /// of a process-level client ([`Self::process_grpc_connector`]) that has its
    /// own `tls.bundle`. `None` keeps the default bundle.
    ///
    /// # Errors
    /// `name` is not a defined bundle.
    pub fn with_default_bundle(mut self, name: Option<&str>) -> Result<Self, String> {
        self.default_bundle = self.resolve(name)?;
        Ok(self)
    }

    /// These settings with the secure installation profile on or off
    /// (`tls.secure_profile`, ADR-0013 "Secure installation profile"). Under
    /// the profile, a `native` client bundle also needs an identity
    /// ([`Self::check_client`]), and with mode `none` every inter-process
    /// client may dial only a local endpoint ([`TlsRequirement::LocalOnly`]).
    #[must_use]
    pub fn with_secure_profile(mut self, on: bool) -> Self {
        self.secure_profile = on;
        self
    }

    /// The inter-process protection mode.
    #[must_use]
    pub fn mode(&self) -> BetweenProcesses {
        self.mode
    }

    /// Whether the secure installation profile is on.
    #[must_use]
    pub fn secure_profile(&self) -> bool {
        self.secure_profile
    }

    /// Under the secure profile with mode `none`: every inter-process
    /// endpoint must be local, whatever its scheme.
    fn local_only(&self) -> bool {
        self.secure_profile && self.mode == BetweenProcesses::None
    }

    /// The bundle named `name`.
    #[must_use]
    pub fn bundle(&self, name: &str) -> Option<&Arc<TlsBundle>> {
        self.bundles.get(name)
    }

    /// Every bundle, by name.
    #[must_use]
    pub fn bundles(&self) -> &BTreeMap<String, Arc<TlsBundle>> {
        &self.bundles
    }

    /// The default client bundle (`tls.client.bundle`).
    #[must_use]
    pub fn default_bundle(&self) -> Option<&Arc<TlsBundle>> {
        self.default_bundle.as_ref()
    }

    /// The bundle of a client that names `name` (or none: the default).
    ///
    /// # Errors
    /// `name` is not a defined bundle.
    pub fn resolve(&self, name: Option<&str>) -> Result<Option<Arc<TlsBundle>>, String> {
        match name {
            Some(name) => self
                .bundles
                .get(name)
                .cloned()
                .map(Some)
                .ok_or_else(|| format!("TLS bundle `{name}` is not defined in tls.bundles")),
            None => Ok(self.default_bundle.clone()),
        }
    }

    /// The TLS requirement of an inter-process client whose own setting is
    /// `explicit` (`require_tls`), in this mode:
    ///
    /// - `native`: always required, local endpoints exempt. An explicit
    ///   `false` is refused at start-up ([`Self::check_client`]).
    /// - `mesh`: plaintext to the local proxy is the norm, so an unset
    ///   `require_tls` is `false` even in a FIPS build; an explicit `true`
    ///   stays.
    /// - `none`: `explicit`, else the build default (`true` in FIPS builds).
    /// - `none` under the secure profile: only local endpoints
    ///   ([`TlsRequirement::LocalOnly`]), whatever `explicit` says.
    #[must_use]
    pub fn requirement(&self, explicit: Option<bool>) -> TlsRequirement {
        if self.local_only() {
            return TlsRequirement::LocalOnly;
        }
        let required = match self.mode {
            BetweenProcesses::Native => return TlsRequirement::RequiredExceptLocal,
            BetweenProcesses::Mesh => explicit.unwrap_or(false),
            BetweenProcesses::None => {
                explicit.unwrap_or_else(crate::runtime::config::default_require_tls)
            }
        };
        if required {
            TlsRequirement::Required
        } else {
            TlsRequirement::Optional
        }
    }

    /// The `native` checks of one inter-process client: `require_tls` is not
    /// `false`, the bundle it uses exists and has a `ca`, and under the
    /// secure profile also a certificate and private key (ADR-0013 "Secure
    /// installation profile"). In other modes only the bundle name is
    /// checked.
    ///
    /// # Errors
    /// The message says which rule failed.
    pub fn check_client(
        &self,
        bundle: Option<&str>,
        require_tls: Option<bool>,
    ) -> Result<(), String> {
        let resolved = self.resolve(bundle)?;
        if self.mode != BetweenProcesses::Native {
            return Ok(());
        }
        if require_tls == Some(false) {
            return Err(
                "`require_tls: false` contradicts `tls.between_processes: native`".to_owned(),
            );
        }
        match resolved {
            None => Err(
                "`tls.between_processes: native` needs a client bundle: set `tls.client.bundle` \
                 or this client's `tls.bundle`"
                    .to_owned(),
            ),
            Some(bundle) if !bundle.has_ca() => Err(format!(
                "TLS bundle `{}` has no `ca`; under `tls.between_processes: native` an \
                 inter-process client verifies servers against the bundle's `ca`, not the \
                 default roots",
                bundle.name()
            )),
            Some(bundle) if self.secure_profile && !bundle.has_identity() => Err(format!(
                "TLS bundle `{}` has no `certificate` and `private_key`; under the secure \
                 profile (tls.secure_profile) an inter-process client presents a client \
                 certificate, since every inter-process listener requires one",
                bundle.name()
            )),
            Some(_) => Ok(()),
        }
    }

    /// The TLS connector of a gRPC client to the `DirectoryService` at
    /// `endpoint` (`TOOLKIT_DIRECTORY_ENDPOINT`, api-gateway's
    /// `gateway_proxy.directory_endpoint`): [`Self::process_grpc_connector`]
    /// for the client named `directory`.
    ///
    /// # Errors
    /// See [`Self::process_grpc_connector`].
    pub fn directory_connector(
        &self,
        endpoint: &str,
    ) -> Result<Option<toolkit_http::H2TlsConnector>, String> {
        self.process_grpc_connector("directory", endpoint)
    }

    /// The TLS connector of a process-level gRPC client with no per-client
    /// settings (the directory client, the cluster remote client), for
    /// `endpoint`, checked against the mode before any channel exists, so no
    /// credential is sent to a refused endpoint:
    ///
    /// - `https`: a connector on the default client bundle
    ///   (`tls.client.bundle`), or the `WebPKI` roots without one.
    /// - anything else: `None` (tonic's own connector). Under `native` only a
    ///   loopback IP literal, a UDS or a named pipe is allowed; a host name,
    ///   `localhost` included, is refused (ADR-0013 "Exemptions").
    /// - under the secure profile with mode `none`, an endpoint that is not
    ///   local is refused whatever its scheme.
    ///
    /// `client` names the client in messages.
    ///
    /// # Errors
    /// The endpoint is refused under `native`, or the TLS config cannot be
    /// built from the bundle.
    pub fn process_grpc_connector(
        &self,
        client: &str,
        endpoint: &str,
    ) -> Result<Option<toolkit_http::H2TlsConnector>, String> {
        if self.local_only() && !toolkit_security::tls::is_local_endpoint(endpoint) {
            return Err(format!(
                "{client} endpoint {endpoint}: the secure profile (tls.secure_profile) with \
                 tls.between_processes none allows only a loopback IP literal, a UDS or a named \
                 pipe (a host name, localhost included, gets no exemption)"
            ));
        }
        if crate::runtime::config::is_https(endpoint) {
            return toolkit_http::H2TlsConnector::new(self.default_bundle.clone(), None)
                .map(Some)
                .map_err(|e| format!("{client} client: cannot build the TLS config: {e}"));
        }
        if self.mode == BetweenProcesses::Native
            && !toolkit_security::tls::is_local_endpoint(endpoint)
        {
            return Err(format!(
                "{client} endpoint {endpoint}: tls.between_processes is native, so it must be \
                 dialled over https, or in plaintext only at a loopback IP literal, a UDS or a \
                 named pipe (a host name, localhost included, gets no exemption)"
            ));
        }
        Ok(None)
    }

    /// Configure `builder` for a process-level inter-process client that has
    /// no per-client settings (the edge reverse proxy, the `OpenAPI` spec
    /// fetcher): the default bundle, and the transport of this mode.
    /// `native` requires TLS with the local exemption; `mesh` allows
    /// plaintext even where the FIPS default would refuse it; `none` keeps
    /// the builder's transport, or under the secure profile allows only
    /// loopback IP literals.
    #[must_use]
    pub fn configure_http_client(
        &self,
        builder: toolkit_http::HttpClientBuilder,
    ) -> toolkit_http::HttpClientBuilder {
        let builder = match &self.default_bundle {
            Some(bundle) => builder.tls_bundle(Arc::clone(bundle)),
            None => builder,
        };
        if self.local_only() {
            return builder.transport(toolkit_http::TransportSecurity::LoopbackOnly);
        }
        match self.mode {
            BetweenProcesses::Native => {
                builder.transport(toolkit_http::TransportSecurity::TlsOnlyExceptLoopback)
            }
            BetweenProcesses::Mesh => {
                builder.transport(toolkit_http::TransportSecurity::AllowInsecureHttp)
            }
            BetweenProcesses::None => builder,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_tests.rs"]
mod tls_tests;

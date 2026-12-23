//! The process's TLS settings at start-up (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`): load the bundles of `tls`,
//! check every configured client against the inter-process mode, and start
//! the bundle reloaders; build the server TLS of `oop_http.tls` and check the
//! listener and its advertised URI against the mode.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use tokio_util::sync::CancellationToken;
use toolkit_contract::runtime::tls::ClientTlsContext;
use toolkit_security::tls::{
    BetweenProcesses, ClientAuth, ListenerTlsConfig, ServerTls, TlsBundle, TlsBundleSpec,
    is_loopback_ip_literal, secure_profile_listener_violation,
};

use super::config::{AppConfig, TlsConfig};

/// The loaded TLS settings of this process.
#[derive(Debug)]
pub struct ProcessTls {
    mode: BetweenProcesses,
    context: ClientTlsContext,
}

impl ProcessTls {
    /// Load every bundle of `config.tls` and check the process-wide settings:
    /// the mesh declaration and the default client bundle. The clients under
    /// `gears.<gear>.clients` are checked by [`Self::check_clients`], for the
    /// gears linked into the binary only, once the runtime has discovered
    /// them: a shared config may list gears of other binaries.
    ///
    /// # Errors
    /// A bundle does not load (unreadable, malformed, expired, key mismatch),
    /// a name is undefined, or the default client bundle breaks a rule of the
    /// mode. The message names the config path.
    pub fn load(config: &AppConfig) -> Result<Self> {
        let tls = &config.tls;
        check_mesh(tls)?;
        let mut bundles = BTreeMap::new();
        for (name, bundle) in &tls.bundles {
            let spec = TlsBundleSpec::new(
                bundle.certificate.clone(),
                bundle.private_key.clone(),
                bundle.ca.clone(),
            )
            .with_min_version(bundle.min_version)
            .with_reload_interval(bundle.reload_interval);
            bundles.insert(name.clone(), TlsBundle::load(name, spec)?);
        }
        let context = ClientTlsContext::new(
            tls.between_processes,
            bundles,
            tls.client.as_ref().map(|c| c.bundle.as_str()),
        )
        .map_err(anyhow::Error::msg)?
        .with_secure_profile(tls.secure_profile);
        let loaded = Self {
            mode: tls.between_processes,
            context,
        };
        loaded.check_default_client()?;
        if tls.secure_profile {
            check_secure_profile(&loaded.context)?;
        }
        if let Some(warning) = mesh_fips_warning(loaded.mode, cfg!(feature = "fips")) {
            tracing::warn!(mesh = tls.mesh.as_deref().unwrap_or_default(), "{warning}");
        }
        if loaded.mode == BetweenProcesses::Mesh {
            tracing::info!(
                mesh = tls.mesh.as_deref().unwrap_or_default(),
                "inter-process traffic is protected by the declared service mesh"
            );
        }
        Ok(loaded)
    }

    /// The `native` check that needs no client: a default client bundle with
    /// `ca` exists, so every client wired without its own settings (through
    /// the directory, or with default tuning) has one.
    fn check_default_client(&self) -> Result<()> {
        if self.mode == BetweenProcesses::Native {
            self.context
                .check_client(None, None)
                .map_err(|e| anyhow::anyhow!("tls.client: {e}"))?;
        }
        Ok(())
    }

    /// Check every client configured under `gears.<gear>.clients` of `gears`
    /// against these settings. See
    /// [`check_client_tls`](crate::clients_config::check_client_tls).
    ///
    /// # Errors
    /// The message names the config path of the first client that fails.
    pub fn check_clients<'a>(
        &self,
        config: &dyn crate::config::ConfigProvider,
        gears: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        crate::clients_config::check_client_tls(config, gears, &self.context)
    }

    /// The inter-process protection mode.
    #[must_use]
    pub fn mode(&self) -> BetweenProcesses {
        self.mode
    }

    /// The settings every inter-process client of this process gets.
    #[must_use]
    pub fn client_context(&self) -> ClientTlsContext {
        self.context.clone()
    }

    /// Poll every bundle with a non-zero `reload_interval` until `cancel`,
    /// and, with `otel`, export the reload failures of each bundle as the
    /// counter `toolkit.tls.bundle.reload_failures` and the remaining
    /// validity of each leaf as the gauge
    /// `toolkit.tls.bundle.leaf_remaining_validity`.
    pub fn spawn_reloaders(&self, cancel: &CancellationToken) {
        for bundle in self.context.bundles().values() {
            let stop = cancel.clone().cancelled_owned();
            tokio::spawn(Arc::clone(bundle).watch(stop));
        }
        #[cfg(feature = "otel")]
        register_bundle_metrics(&self.context);
    }
}

/// The process-level TLS check of the secure installation profile (ADR-0013,
/// "Secure installation profile"; #6292), run at start-up when
/// `tls.secure_profile` is on, and the entry point the installation profile
/// calls:
///
/// - `native`: the default client bundle (`tls.client.bundle`) has a
///   `certificate`, a `private_key` and a `ca`. Each client's own
///   `tls.bundle` is held to the same rule by [`ProcessTls::check_clients`]
///   when `context` carries the profile
///   ([`ClientTlsContext::with_secure_profile`]).
/// - `none`: accepted, as a single-host installation on loopback: every
///   inter-process listener must then be bound to loopback, a UDS or a named
///   pipe (checked where each listener is built, by
///   [`secure_profile_listener_violation`]), and every inter-process client
///   refuses an endpoint that is not local when it connects
///   ([`ClientTlsContext::local_only`]), keeping its own TLS requirement.
/// - `mesh`: the mode checks suffice; the operator carries the requirement-7
///   conditions of the mesh.
///
/// With the profile on, the listener rule applies to `oop_http`,
/// api-gateway's internal listener and grpc-hub, and api-gateway does not
/// serve internal routes on its edge listener when its internal listener is
/// configured.
///
/// # Errors
/// The default client bundle of a `native` process is missing or lacks an
/// identity or a `ca`.
pub fn check_secure_profile(context: &ClientTlsContext) -> Result<()> {
    match context.mode() {
        BetweenProcesses::Native => {
            let bundle = context.default_bundle().ok_or_else(|| {
                anyhow::anyhow!(
                    "tls.client.bundle: the secure profile (tls.secure_profile) needs a default \
                     client bundle under `tls.between_processes: native`"
                )
            })?;
            if !bundle.has_identity() || !bundle.has_ca() {
                anyhow::bail!(
                    "tls.client.bundle: TLS bundle `{}` needs `certificate`, `private_key` and \
                     `ca` under the secure profile (tls.secure_profile): every inter-process \
                     listener requires a client certificate, and servers are verified against \
                     the bundle's `ca`",
                    bundle.name()
                );
            }
            tracing::info!(
                bundle = bundle.name(),
                "secure profile: inter-process traffic is protected by native mTLS"
            );
        }
        BetweenProcesses::None => tracing::info!(
            "secure profile with tls.between_processes none: inter-process listeners \
             are limited to loopback, a UDS or a named pipe, and client endpoints to loopback \
             or a UDS"
        ),
        BetweenProcesses::Mesh => tracing::info!(
            "secure profile: inter-process traffic is protected by the declared service mesh"
        ),
    }
    Ok(())
}

/// `tls.mesh` is required, and non-empty, under `mesh`; set in another mode
/// it has no effect, which is worth a warning.
fn check_mesh(tls: &TlsConfig) -> Result<()> {
    let declared = tls.mesh.as_deref().map(str::trim).filter(|m| !m.is_empty());
    match (tls.between_processes, declared) {
        (BetweenProcesses::Mesh, None) => anyhow::bail!(
            "tls.mesh: `tls.between_processes: mesh` requires the mesh that protects \
             inter-process traffic to be declared (for example `istio`)"
        ),
        (BetweenProcesses::Mesh, Some(_)) | (_, None) => Ok(()),
        (mode, Some(_)) => {
            tracing::warn!(
                between_processes = %mode,
                "tls.mesh is set but has no effect unless tls.between_processes is mesh"
            );
            Ok(())
        }
    }
}

/// Under `mesh` in a FIPS build, inter-process clients send plaintext to
/// the local proxy, and the channel's cryptography is the mesh's, outside
/// this binary's FIPS boundary (ADR-0013 "Modes").
fn mesh_fips_warning(mode: BetweenProcesses, fips_build: bool) -> Option<&'static str> {
    (fips_build && mode == BetweenProcesses::Mesh).then_some(
        "tls.between_processes is mesh in a FIPS build: inter-process clients no longer \
         require TLS by default, and the encryption of inter-process traffic is done by the \
         mesh, outside this binary's FIPS boundary",
    )
}

#[cfg(feature = "otel")]
fn register_bundle_metrics(context: &ClientTlsContext) {
    use opentelemetry::KeyValue;

    if context.bundles().is_empty() {
        return;
    }
    let scope = opentelemetry::InstrumentationScope::builder("toolkit.tls").build();
    let meter = opentelemetry::global::meter_with_scope(scope);
    let bundles: Vec<Arc<TlsBundle>> = context.bundles().values().cloned().collect();
    let identities: Vec<Arc<TlsBundle>> = bundles
        .iter()
        .filter(|bundle| bundle.has_identity())
        .cloned()
        .collect();
    if !identities.is_empty() {
        // Negative once the leaf has expired. Read from the material in use,
        // so a reload is reflected at the next collection.
        let _gauge: opentelemetry::metrics::ObservableGauge<f64> = meter
            .f64_observable_gauge("toolkit.tls.bundle.leaf_remaining_validity")
            .with_unit("s")
            .with_description(
                "Seconds until the leaf certificate of a TLS bundle expires (negative when expired)",
            )
            .with_callback(move |observer| {
                let now = std::time::SystemTime::now();
                for bundle in &identities {
                    if let Some(remaining) = leaf_remaining_seconds(&bundle.current(), now) {
                        observer.observe(
                            remaining,
                            &[KeyValue::new("bundle", bundle.name().to_owned())],
                        );
                    }
                }
            })
            .build();
    }
    // The SDK keeps the callback registered for the meter provider's lifetime;
    // the handle itself holds nothing.
    let _counter: opentelemetry::metrics::ObservableCounter<u64> = meter
        .u64_observable_counter("toolkit.tls.bundle.reload_failures")
        .with_description("Failed reloads of a TLS bundle; the previous material stays in use")
        .with_callback(move |observer| {
            for bundle in &bundles {
                observer.observe(
                    bundle.reload_failures(),
                    &[KeyValue::new("bundle", bundle.name().to_owned())],
                );
            }
        })
        .build();
}

/// Seconds from `now` until the leaf of `material` expires; negative once it
/// has. `None` without an identity.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
fn leaf_remaining_seconds(
    material: &toolkit_security::tls::TlsMaterial,
    now: std::time::SystemTime,
) -> Option<f64> {
    let not_after = material.leaf_not_after()?;
    Some(match not_after.duration_since(now) {
        Ok(left) => left.as_secs_f64(),
        Err(past) => -past.duration().as_secs_f64(),
    })
}

/// The server TLS of `oop_http.tls` from the process bundles.
///
/// # Errors
/// The bundle is not defined, has no identity, has no `ca` for
/// `client_auth: optional | required`, or the provider cannot build the
/// server config. The message names `oop_http.tls`.
pub(crate) fn oop_listener_tls(
    tls: Option<&ListenerTlsConfig>,
    context: Option<&ClientTlsContext>,
) -> Result<Option<Arc<ServerTls>>> {
    listener_tls("oop_http.tls", tls, context)
}

/// The server TLS of a listener's `tls` block (at config path `setting`).
fn listener_tls(
    setting: &str,
    tls: Option<&ListenerTlsConfig>,
    context: Option<&ClientTlsContext>,
) -> Result<Option<Arc<ServerTls>>> {
    let Some(tls) = tls else {
        return Ok(None);
    };
    let bundle = context
        .and_then(|context| context.bundle(&tls.bundle))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{setting}.bundle: TLS bundle `{}` is not defined in tls.bundles",
                tls.bundle
            )
        })?;
    // HTTP/1.1 only: axum's `http2` feature is not enabled for ToolKit, and a
    // client that offers h2 then settles on HTTP/1.1.
    let server = ServerTls::new(
        Arc::clone(bundle),
        tls.client_auth,
        vec![b"http/1.1".to_vec()],
    )
    .map_err(|e| anyhow::anyhow!("{setting}: {e}"))?;
    Ok(Some(Arc::new(server)))
}

/// The start-up warning for a TLS listener with `client_auth: required`
/// and no plaintext probe listener: kubelet `httpGet` probes cannot present
/// a client certificate, so they would fail on the TLS listener.
pub(crate) fn probe_warning(
    tls: Option<&ServerTls>,
    probe_bind_addr: Option<SocketAddr>,
) -> Option<&'static str> {
    let required = tls.is_some_and(|tls| tls.client_auth() == ClientAuth::Required);
    (required && probe_bind_addr.is_none()).then_some(
        "oop_http.tls has client_auth: required and oop_http.probe_bind_addr is not set: probes \
         that present no client certificate (kubelet httpGet) fail on the TLS listener; set \
         probe_bind_addr and point the probes at it",
    )
}

/// What [`check_oop_listener`] checks.
#[derive(Debug)]
pub(crate) struct OopListenerCheck<'a> {
    /// The inter-process protection mode.
    pub mode: BetweenProcesses,
    /// The address the listener binds.
    pub listen_addr: SocketAddr,
    /// The advertised URI: explicit, or derived from the bind.
    pub advertise_uri: &'a str,
    /// Whether `advertise_uri` was configured rather than derived.
    pub advertise_explicit: bool,
    /// The listener's server TLS.
    pub tls: Option<&'a ServerTls>,
    /// Whether the secure installation profile is on.
    pub secure_profile: bool,
}

/// The listener-side rules of ADR-0013 for `oop_http`:
///
/// - With `oop_http.tls`, an `http` advertised URI is refused.
/// - `native`: a listener not bound to a loopback address has `oop_http.tls`;
///   an advertised URI that is not `https` is refused unless its host is a
///   loopback IP literal; a listener bound to an unspecified or non-loopback
///   IP needs an explicit `advertise_uri` whose host matches a SAN of the
///   bundle's leaf.
/// - `mesh`: a listener not bound to a loopback address has no
///   `oop_http.tls` (no double encryption).
///
/// A listener bound to a loopback address is exempt from the mode rules.
/// Elsewhere (outside `native`, or a loopback bind under `native`) an
/// advertised host that matches no SAN only warns.
///
/// Under the secure profile, also the listener rule of
/// [`secure_profile_listener_violation`].
///
/// # Errors
/// The first rule broken, naming the config path.
pub(crate) fn check_oop_listener(check: &OopListenerCheck<'_>) -> Result<()> {
    check_listener(
        &ListenerSettings {
            tls: "oop_http.tls",
            advertise_uri: "oop_http.advertise_uri",
            listen_addr: "oop_http.listen_addr",
        },
        check,
    )
}

/// The config paths of one listener's settings, for messages.
struct ListenerSettings {
    tls: &'static str,
    advertise_uri: &'static str,
    listen_addr: &'static str,
}

fn check_listener(names: &ListenerSettings, check: &OopListenerCheck<'_>) -> Result<()> {
    let uri = url::Url::parse(check.advertise_uri)
        .with_context(|| format!("{}: not a valid URL", names.advertise_uri))?;
    let https = uri.scheme() == "https";
    let host = uri.host_str().unwrap_or_default();
    let loopback_bind = check.listen_addr.ip().is_loopback();

    if check.tls.is_some() && !https {
        anyhow::bail!(
            "{}: `{}` is not https, but the listener serves TLS ({} is set); advertise an \
             https URI or leave advertise_uri unset",
            names.advertise_uri,
            check.advertise_uri,
            names.tls
        );
    }
    match check.mode {
        BetweenProcesses::Native => {
            if check.tls.is_none() && !loopback_bind {
                anyhow::bail!(
                    "{}: `tls.between_processes: native` requires TLS on a listener that is not \
                     bound to a loopback address ({} is {})",
                    names.tls,
                    names.listen_addr,
                    check.listen_addr
                );
            }
            if !https && !is_loopback_ip_literal(host) {
                anyhow::bail!(
                    "{}: `{}` is not https; under `tls.between_processes: native` only a \
                     loopback IP literal may be advertised without TLS",
                    names.advertise_uri,
                    check.advertise_uri
                );
            }
            if !loopback_bind {
                if !check.advertise_explicit {
                    anyhow::bail!(
                        "{}: must be set under `tls.between_processes: native` when the listener \
                         is bound to {} (not loopback): the URI derived from the bind address is \
                         refused; advertise a host that a SAN of the certificate names",
                        names.advertise_uri,
                        check.listen_addr
                    );
                }
                if let Some(tls) = check.tls
                    && !tls.bundle().current().leaf_matches_host(host)
                {
                    anyhow::bail!(
                        "{}: host `{host}` matches no SAN of the leaf certificate of TLS bundle \
                         `{}`; clients dialling it would refuse the handshake",
                        names.advertise_uri,
                        tls.bundle().name()
                    );
                }
            }
        }
        BetweenProcesses::Mesh => {
            if check.tls.is_some() && !loopback_bind {
                anyhow::bail!(
                    "{}: must not be set under `tls.between_processes: mesh`: the mesh already \
                     encrypts inter-process traffic (no double encryption)",
                    names.tls
                );
            }
        }
        BetweenProcesses::None => {}
    }
    if check.secure_profile
        && let Some(why) = secure_profile_listener_violation(
            check.mode,
            Some(check.listen_addr),
            check.tls.map(ServerTls::client_auth),
        )
    {
        anyhow::bail!(
            "{} ({}), {}: {why}",
            names.listen_addr,
            check.listen_addr,
            names.tls
        );
    }
    // Under `native` a non-loopback bind already refused a mismatch above;
    // every other case (any mode with a loopback bind, `none`, `mesh`) warns.
    if let Some(tls) = check.tls
        && !tls.bundle().current().leaf_matches_host(host)
    {
        tracing::warn!(
            advertise_uri = check.advertise_uri,
            bundle = tls.bundle().name(),
            "{}: the advertised host matches no SAN of the TLS leaf certificate; clients \
             verifying the server name will refuse the handshake",
            names.advertise_uri
        );
    }
    Ok(())
}

/// Load the process TLS settings, with the error context every entry point
/// shares. Every mode is accepted: the client checks, and the listener checks
/// of `oop_http`, Flight Control's internal listener and grpc-hub, enforce
/// `native` and `mesh` (ADR-0013 "Implementation plan"). Logs the effective
/// mode, `none` included, so an installation that left it unset can see it.
///
/// # Errors
/// See [`ProcessTls::load`].
pub(crate) fn load_process_tls(config: &AppConfig) -> Result<ProcessTls> {
    let loaded = ProcessTls::load(config).context("TLS settings (tls, gears.*.clients.*.tls)")?;
    tracing::info!(
        "tls.between_processes: {}, tls.secure_profile: {}",
        loaded.mode,
        loaded.context.secure_profile()
    );
    Ok(loaded)
}

/// The config paths of an inter-process listener's settings, named in
/// start-up errors (for example `api-gateway.config.internal_tls`).
#[derive(Debug, Clone, Copy)]
pub struct ListenerSettingPaths {
    /// The listener's `tls` block.
    pub tls: &'static str,
    /// The listener's advertised URI.
    pub advertise_uri: &'static str,
    /// The listener's bind address.
    pub listen_addr: &'static str,
}

/// The config paths of api-gateway's internal listener in Flight Control
/// (ADR-0013, "Flight Control internal listener").
pub const API_GATEWAY_INTERNAL_LISTENER: ListenerSettingPaths = ListenerSettingPaths {
    tls: "api-gateway.config.internal_tls",
    advertise_uri: "api-gateway.config.internal_advertise_uri",
    listen_addr: "api-gateway.config.internal_bind_addr",
};

/// What [`check_listener_tls`] checks: an inter-process listener other than
/// `oop_http`, such as api-gateway's internal listener.
#[derive(Debug)]
pub struct ListenerTlsCheck<'a> {
    /// The inter-process protection mode.
    pub mode: BetweenProcesses,
    /// The address the listener binds.
    pub listen_addr: SocketAddr,
    /// The advertised URI: explicit, or derived from the bind.
    pub advertise_uri: &'a str,
    /// Whether `advertise_uri` was configured rather than derived.
    pub advertise_explicit: bool,
    /// The listener's server TLS.
    pub tls: Option<&'a ServerTls>,
    /// Whether the secure installation profile is on.
    pub secure_profile: bool,
}

/// The server TLS of an inter-process listener's `tls` block (`setting` is
/// its config path), from the process bundles in `context`; `None` without
/// a `tls` block. Built as for `oop_http.tls`.
///
/// # Errors
/// The bundle is not defined, has no identity, has no `ca` for
/// `client_auth: optional | required`, or the provider cannot build the
/// server config. The message names `setting`.
pub fn build_listener_tls(
    setting: &str,
    tls: Option<&ListenerTlsConfig>,
    context: Option<&ClientTlsContext>,
) -> Result<Option<Arc<ServerTls>>> {
    listener_tls(setting, tls, context)
}

/// The listener-side rules of ADR-0013 that apply to `oop_http`, for another
/// inter-process listener: the `https` advertise rules, and under `native`
/// TLS on a non-loopback bind and an explicit advertised host that a SAN of
/// the leaf names; under `mesh` no TLS on a non-loopback bind; under the
/// secure profile the listener rule of [`secure_profile_listener_violation`].
///
/// # Errors
/// The first rule broken, naming the config path from `paths`.
pub fn check_listener_tls(
    paths: &ListenerSettingPaths,
    check: &ListenerTlsCheck<'_>,
) -> Result<()> {
    check_listener(
        &ListenerSettings {
            tls: paths.tls,
            advertise_uri: paths.advertise_uri,
            listen_addr: paths.listen_addr,
        },
        &OopListenerCheck {
            mode: check.mode,
            listen_addr: check.listen_addr,
            advertise_uri: check.advertise_uri,
            advertise_explicit: check.advertise_explicit,
            tls: check.tls,
            secure_profile: check.secure_profile,
        },
    )
}

/// Under `native`, an api-gateway host (Flight Control, or any process that
/// runs api-gateway) must serve the routes other processes call on its
/// internal listener (ADR-0013 "Modes"): the edge listener is outside
/// ADR-0013 and may stay plaintext, so without the internal listener those
/// calls would not be encrypted.
///
/// # Errors
/// The mode is `native` and the internal listener is not configured.
pub fn check_internal_listener_configured(mode: BetweenProcesses, configured: bool) -> Result<()> {
    if mode == BetweenProcesses::Native && !configured {
        anyhow::bail!(
            "{}: `tls.between_processes: native` requires api-gateway's internal listener in \
             every process that runs api-gateway: other processes call the routes it hosts \
             there, with TLS, while the edge listener (bind_addr) is outside the \
             inter-process checks",
            API_GATEWAY_INTERNAL_LISTENER.listen_addr
        );
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_tests.rs"]
mod tests;

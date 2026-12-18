//! The process's TLS settings at start-up (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`): load the bundles of `tls`,
//! check every configured client against the inter-process mode, and start
//! the bundle reloaders.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use tokio_util::sync::CancellationToken;
use toolkit_contract::runtime::tls::ClientTlsContext;
use toolkit_security::tls::{BetweenProcesses, TlsBundle, TlsBundleSpec};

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
        .map_err(anyhow::Error::msg)?;
        let loaded = Self {
            mode: tls.between_processes,
            context,
        };
        loaded.check_default_client()?;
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

    /// Refuse `native` and `mesh` until every check of the mode exists
    /// (ADR-0013 "Implementation plan"): the server-side checks arrive with
    /// TLS-2 and gRPC with TLS-3, which lifts this refusal.
    ///
    /// # Errors
    /// The mode is `native` or `mesh`.
    pub fn refuse_unenforced_mode(&self) -> Result<()> {
        refuse_unenforced_mode(self.mode)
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
    /// counter `toolkit.tls.bundle.reload_failures`.
    pub fn spawn_reloaders(&self, cancel: &CancellationToken) {
        for bundle in self.context.bundles().values() {
            let stop = cancel.clone().cancelled_owned();
            tokio::spawn(Arc::clone(bundle).watch(stop));
        }
        #[cfg(feature = "otel")]
        register_reload_failure_metric(&self.context);
    }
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

fn refuse_unenforced_mode(mode: BetweenProcesses) -> Result<()> {
    match mode {
        BetweenProcesses::None => Ok(()),
        mode => anyhow::bail!(
            "tls.between_processes: `{mode}` is not enforced yet: the client-side checks exist, \
             but the listener and gRPC checks arrive in later steps of #6470, and start-up \
             refuses a mode it cannot enforce (ADR-0013). Use `none` until then"
        ),
    }
}

#[cfg(feature = "otel")]
fn register_reload_failure_metric(context: &ClientTlsContext) {
    use opentelemetry::KeyValue;

    if context.bundles().is_empty() {
        return;
    }
    let scope = opentelemetry::InstrumentationScope::builder("toolkit.tls").build();
    let meter = opentelemetry::global::meter_with_scope(scope);
    let bundles: Vec<Arc<TlsBundle>> = context.bundles().values().cloned().collect();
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

/// Load the process TLS settings and apply the staging refusal, with the
/// error context every entry point shares.
///
/// # Errors
/// See [`ProcessTls::load`] and [`ProcessTls::refuse_unenforced_mode`].
pub(crate) fn load_process_tls(config: &AppConfig) -> Result<ProcessTls> {
    let tls = ProcessTls::load(config).context("TLS settings (tls, gears.*.clients.*.tls)")?;
    tls.refuse_unenforced_mode()?;
    Ok(tls)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_tests.rs"]
mod tests;

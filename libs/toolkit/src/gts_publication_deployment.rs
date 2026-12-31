//! Deployment publication: publish the manifests of the given descriptors to an explicit
//! remote registry, without running any gear.
//!
//! [`publish`] does not check `gears.<gear>.enabled`: pass
//! [`enabled_descriptors`](super::enabled_descriptors) to leave out the disabled gears.
//!
//! The job uses only the [`GtsPublicationDescriptor`]s and the effective
//! configuration: no gear instance, `init`, database, bootstrap or plugin
//! binding. Each descriptor's registry wiring is bound to `registry_endpoint`
//! with the given client tuning, which carries the platform credential. All
//! publications run concurrently under one deadline: a waiting derived-type
//! publisher never delays a base-type one in the same job.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use toolkit_contract::wiring::ClientTuning;

use super::{
    GtsPublicationDescriptor, GtsPublicationError, PreparedGtsPublication, check_ownership,
};
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::discovery::StaticEndpointResolver;

/// How one publisher ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GtsDeploymentOutcome {
    /// Every document admitted (or nothing to publish).
    Published { documents: usize },
    /// A terminal refusal; the message names the publisher and GTS ids.
    Refused(String),
    /// Not confirmed before the job's deadline or the gear's own publication
    /// budget. `unconfirmed` lists the manifest's GTS ids: some of them may
    /// already be admitted.
    DeadlineExceeded { unconfirmed: Vec<String> },
    /// Deadline expiry with the final error or last known pending details.
    DeadlineExceededWithDetails(String),
    /// The caller cancelled the job first; `unconfirmed` as above.
    Cancelled { unconfirmed: Vec<String> },
    /// Cancellation with the last known pending details.
    CancelledWithDetails(String),
}

/// The result of a deployment publication, one entry per publisher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GtsDeploymentReport {
    pub publishers: Vec<(&'static str, GtsDeploymentOutcome)>,
}

impl GtsDeploymentReport {
    /// Whether every publisher succeeded.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.publishers
            .iter()
            .all(|(_, outcome)| matches!(outcome, GtsDeploymentOutcome::Published { .. }))
    }
}

impl fmt::Display for GtsDeploymentReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (gear, outcome) in &self.publishers {
            match outcome {
                GtsDeploymentOutcome::Published { documents } => {
                    writeln!(f, "{gear}: published ({documents} documents)")?;
                }
                GtsDeploymentOutcome::Refused(message) => {
                    writeln!(f, "{gear}: refused: {message}")?;
                }
                GtsDeploymentOutcome::DeadlineExceeded { unconfirmed } => writeln!(
                    f,
                    "{gear}: deadline exceeded; not confirmed (some may be admitted): {}",
                    unconfirmed.join(", ")
                )?,
                GtsDeploymentOutcome::DeadlineExceededWithDetails(detail) => {
                    writeln!(
                        f,
                        "{gear}: deadline exceeded; last publication detail: {detail}"
                    )?;
                }
                GtsDeploymentOutcome::Cancelled { unconfirmed } => writeln!(
                    f,
                    "{gear}: cancelled; not confirmed (some may be admitted): {}",
                    unconfirmed.join(", ")
                )?,
                GtsDeploymentOutcome::CancelledWithDetails(detail) => {
                    writeln!(f, "{gear}: cancelled; last publication detail: {detail}")?;
                }
            }
        }
        Ok(())
    }
}

/// Override the endpoint; retain each publisher's configured transport settings.
/// The job's credential replaces the publisher's, and a TLS requirement of the
/// job holds for every publisher: a publisher's wiring can add one, not drop it.
fn publisher_tunings(
    descriptors: &[&GtsPublicationDescriptor],
    config: &dyn ConfigProvider,
    job: &ClientTuning,
    endpoint: &http::Uri,
) -> anyhow::Result<Vec<ClientTuning>> {
    let https = endpoint.scheme_str() == Some("https");
    anyhow::ensure!(
        job.require_tls != Some(true) || https,
        "the publication job requires TLS, but registry endpoint is not https"
    );
    descriptors
        .iter()
        .map(|descriptor| {
            let wiring = crate::clients_config::consumer_wiring(
                config,
                descriptor.gear,
                descriptor.provider,
            )?;
            let mut tuning = if let Some(wiring) = wiring {
                wiring
                    .tuning
                    .with_internal_token_provider(job.internal_token_provider.clone())
                    .with_client_tls(job.client_tls.clone())
            } else {
                job.clone()
            };
            if job.require_tls == Some(true) {
                tuning.require_tls = Some(true);
            }
            // Under `native`, plaintext stays allowed to a loopback IP literal
            // or a UDS (ADR-0013 "Exemptions").
            let local_plaintext = tuning.allows_local_plaintext()
                && toolkit_security::tls::is_local_endpoint(&endpoint.to_string());
            tuning.check_tls().map_err(|e| {
                anyhow::anyhow!(
                    "gears.{}.clients (consumes.{} over defaults): {e}",
                    descriptor.gear,
                    descriptor.provider
                )
            })?;
            // Under the secure profile with mode `none`, only a local registry
            // endpoint may be dialled, whatever its scheme.
            anyhow::ensure!(
                !tuning.local_only()
                    || toolkit_security::tls::is_local_endpoint(&endpoint.to_string()),
                "gears.{}.clients (consumes.{} over defaults): the secure profile \
                 (tls.secure_profile) with tls.between_processes none allows only a registry \
                 endpoint at a loopback IP literal or a UDS",
                descriptor.gear,
                descriptor.provider
            );
            anyhow::ensure!(
                !tuning.effective_require_tls() || https || local_plaintext,
                "gears.{}.clients (consumes.{} over defaults) requires TLS{}, but registry \
                 endpoint is not https",
                descriptor.gear,
                descriptor.provider,
                if tuning.allows_local_plaintext() {
                    " (tls.between_processes is native: plaintext only to a loopback IP literal \
                     or a UDS)"
                } else if tuning.require_tls.is_none() {
                    " (the FIPS-build default; set `require_tls: false` to opt in to plaintext)"
                } else {
                    ""
                }
            );
            Ok(tuning)
        })
        .collect()
}

/// Publish the manifests of `descriptors` for `config` to `registry_endpoint`,
/// concurrently, within `deadline`. Cancelling `cancel`, or dropping the
/// future, ends every publication: they run in this future, not spawned.
///
/// # Errors
/// A setup error before any publication: `deadline` exceeds
/// [`MAX_PUBLICATION_BUDGET`](super::MAX_PUBLICATION_BUDGET), `registry_endpoint` is not an
/// absolute `http`/`https` URI, a manifest does not build, a GTS id has two
/// publishers, or registry wiring fails. Publication
/// results, refusals, the deadline and cancellation included, are in the report.
pub async fn publish(
    descriptors: &[&'static GtsPublicationDescriptor],
    config: &dyn ConfigProvider,
    registry_endpoint: &str,
    tuning: &ClientTuning,
    deadline: Duration,
    cancel: &CancellationToken,
) -> anyhow::Result<GtsDeploymentReport> {
    // The platform credential goes to this endpoint: refuse anything but an
    // absolute URI naming a host, before any wiring.
    // Before any parsing, wiring or credential use: nothing starts on a rejected deadline.
    super::check_publication_budget("the publication deadline", deadline)?;
    // It can carry credentials of its own, so messages show it redacted.
    let shown = toolkit_security::tls::redact_endpoint(registry_endpoint);
    let endpoint: http::Uri = registry_endpoint
        .parse()
        .map_err(|e| anyhow::anyhow!("registry endpoint '{shown}': {e}"))?;
    anyhow::ensure!(
        matches!(endpoint.scheme_str(), Some("http" | "https"))
            && endpoint.host().is_some_and(|host| !host.is_empty()),
        "registry endpoint '{shown}' is not an absolute http(s) URI"
    );
    let deadline_at = tokio::time::Instant::now()
        .checked_add(deadline)
        .ok_or_else(|| anyhow::anyhow!("the publication deadline cannot be represented"))?;
    // Check all TLS policies before passing credentials to any adapter.
    let tunings = publisher_tunings(descriptors, config, tuning, &endpoint)?;
    let hub = ClientHub::new();
    let resolver: Arc<dyn crate::discovery::EndpointResolver> =
        Arc::new(StaticEndpointResolver::new(registry_endpoint));
    let mut prepared = Vec::with_capacity(descriptors.len());
    for (descriptor, tuning) in descriptors.iter().zip(tunings) {
        let owner_hub = hub.for_gear(descriptor.gear);
        // The publisher's client options too: the registry SDK validates and
        // applies them as at boot.
        let options =
            crate::clients_config::consumer_options(config, descriptor.gear, descriptor.provider);
        let wiring_hub = owner_hub.with_client_options(options.clone());
        (descriptor.wire)(&wiring_hub, Arc::clone(&resolver), tuning)
            .map_err(|e| e.context(format!("{}: registry wiring", descriptor.gear)))?;
        if options.is_some_and(|block| !block.is_empty() && !block.was_read()) {
            crate::clients_config::warn_unread_options(descriptor.gear, descriptor.provider);
        }
        prepared.push(
            PreparedGtsPublication::prepare(descriptor, config, &owner_hub)?
                .with_deadline(deadline_at),
        );
    }
    check_ownership(prepared.iter().map(PreparedGtsPublication::gts_manifest))?;

    // Cancelled at the deadline or with the caller's token.
    let stop = cancel.child_token();
    let progress = Arc::new(parking_lot::Mutex::new(
        HashMap::<&'static str, String>::new(),
    ));
    let captured = Arc::clone(&progress);
    let all = super::publish_all(
        &prepared,
        &stop,
        Arc::new(move |gear: &'static str, detail: &str| {
            captured.lock().insert(gear, detail.to_owned());
        }),
        false,
    );
    tokio::pin!(all);
    let (results, deadline_passed) = tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline_at) => {
            // Every unfinished publication ends: past the deadline.
            stop.cancel();
            (all.await, true)
        },
        results = &mut all => (results, false),
    };
    let publishers = prepared
        .iter()
        .zip(results)
        .map(|(plan, (gear, result))| {
            let unconfirmed = || {
                plan.gts_manifest()
                    .documents()
                    .iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            };
            let outcome = match result {
                Ok(()) => GtsDeploymentOutcome::Published {
                    documents: plan.gts_manifest().documents().len(),
                },
                // An opaque error needs the manifest IDs as unconfirmed context.
                Err(GtsPublicationError::Expired { source, .. }) => {
                    let detail = format!("{source:#}");
                    let unconfirmed: Vec<String> = unconfirmed();
                    if unconfirmed.is_empty()
                        || unconfirmed.iter().any(|id| detail.contains(id.as_str()))
                    {
                        GtsDeploymentOutcome::DeadlineExceededWithDetails(detail)
                    } else {
                        GtsDeploymentOutcome::DeadlineExceededWithDetails(format!(
                            "{detail}; not confirmed (some may be admitted): {}",
                            unconfirmed.join(", ")
                        ))
                    }
                }
                Err(GtsPublicationError::Cancelled { .. }) if deadline_passed => {
                    progress.lock().remove(gear).map_or_else(
                        || GtsDeploymentOutcome::DeadlineExceeded {
                            unconfirmed: unconfirmed(),
                        },
                        GtsDeploymentOutcome::DeadlineExceededWithDetails,
                    )
                }
                Err(GtsPublicationError::Cancelled { .. }) => {
                    progress.lock().remove(gear).map_or_else(
                        || GtsDeploymentOutcome::Cancelled {
                            unconfirmed: unconfirmed(),
                        },
                        GtsDeploymentOutcome::CancelledWithDetails,
                    )
                }
                Err(e) => GtsDeploymentOutcome::Refused(format!("{e:#}")),
            };
            (gear, outcome)
        })
        .collect();
    Ok(GtsDeploymentReport { publishers })
}

#[cfg(test)]
#[path = "gts_publication_deployment_tests.rs"]
mod gts_publication_deployment_tests;

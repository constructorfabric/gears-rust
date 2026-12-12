//! The setting types handed in, registered in the Types Registry.
//!
//! A gear states the type of a setting in one place: it hands the document to
//! `SettingsContributionClient::register_settings`. This service then puts
//! the document in the Types Registry, where whoever reads types finds it — a
//! client that renders the form of a value by the declaration's
//! `value_type_id`, say. It goes in through the call a gear's manifest
//! publication makes, so the registry judges it, and a later revision of it,
//! by the same rules.
//!
//! The registry's copy is written here and never read back: the registry
//! takes a revision or a deletion of a type from any platform caller, so what
//! it holds is not evidence of what the owning gear declared. The declaration
//! and the value check are read off the document handed in.

use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::Value;
use settings_service_sdk::SettingKey;
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    AdmissionFailure, GtsId, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt as _,
    PublisherContext, ReconcileOptions, ReconcileOutcome, ReconcilePendingCause, ReconcileReport,
    ReconcileStop,
};

use crate::domain::error::DomainError;

/// The name this service registers under: it is the gear that makes the call.
const PUBLISHER: &str = "settings-service";

/// Registers setting types through the registry's platform contract, resolved
/// from the hub at each call.
pub struct SettingTypeRegistration {
    hub: Arc<ClientHub>,
    cancel: CancellationToken,
}

impl SettingTypeRegistration {
    /// Register through the registry bound in `hub`; a registration in
    /// flight is given up when `cancel` fires.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>, cancel: CancellationToken) -> Self {
        Self { hub, cancel }
    }

    /// Register each document under the key its `$id` spells.
    ///
    /// The answer has one entry for each document, in order: `Ok` when the
    /// registry holds the document now — registered, admitted as a revision
    /// of what it held, or held already — and the registry's reason when it
    /// refused it. A refused document costs no other its registration.
    ///
    /// The documents go in requests of the size the registry's operator
    /// allows (`limits.batch_candidates`), which the registry does not tell a
    /// caller: a request it refuses whole, with no document judged, is made
    /// again in halves, down to one document a request.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry is not bound, could not
    /// be reached, or left a document undecided: nothing is then known of
    /// the documents it did not answer for.
    pub async fn register(
        &self,
        documents: &[(SettingKey, Value)],
    ) -> Result<Vec<Result<(), String>>, DomainError> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let registry = self
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| DomainError::dependency_unavailable("types registry", "be reached", e))?;
        let publisher = PublisherContext {
            name: PUBLISHER.to_owned(),
            version: env!("CARGO_PKG_VERSION")
                .parse()
                .map_err(|e| DomainError::Internal {
                    diagnostic: format!("this gear's version is no publisher version: {e}"),
                })?,
        };
        // The registry is not left to wait, pass after pass, for a type no
        // document of the call brings.
        let mut options = ReconcileOptions::default();
        options.stop_when_stalled = true;

        let mut desired = Vec::with_capacity(documents.len());
        for (key, document) in documents {
            let id = GtsId::try_new(key.as_str()).map_err(|e| DomainError::Internal {
                diagnostic: format!("the setting key `{key}` is no GTS id: {e}"),
            })?;
            desired.push((id, document.clone()));
        }

        // One refusal ends the registry's work on a call, and can leave a
        // document that names another of the same call waiting for it. So
        // what a round left undecided is sent again for as long as a round
        // decides something; a round that decides nothing is the answer.
        let mut verdicts: Vec<Option<Result<(), String>>> = vec![None; desired.len()];
        loop {
            let undecided: Vec<usize> = (0..desired.len())
                .filter(|index| verdicts[*index].is_none())
                .collect();
            if undecided.is_empty() {
                break;
            }
            let round: Vec<(GtsId, Value)> = undecided
                .iter()
                .map(|index| desired[*index].clone())
                .collect();
            let answered = registry
                .reconcile_entities_and_await(
                    &PlatformSecurityContext::outbound_marker(),
                    &publisher,
                    &round,
                    &options,
                    &self.cancel,
                )
                .await;
            let Err(error) = answered else {
                for index in undecided {
                    verdicts[index] = Some(Ok(()));
                }
                break;
            };
            let Some(report) = ReconcileReport::from_canonical(&error) else {
                return Err(unavailable(&error));
            };
            let mut decided = false;
            let mut unanswered = false;
            let mut waiting = Vec::new();
            for index in undecided {
                match report.outcomes.get(&desired[index].0) {
                    Some(ReconcileOutcome::Admitted) => {
                        verdicts[index] = Some(Ok(()));
                        decided = true;
                    }
                    Some(ReconcileOutcome::Rejected(refusal)) => {
                        verdicts[index] = Some(Err(reason_of(refusal)));
                        decided = true;
                    }
                    Some(ReconcileOutcome::Pending(ReconcilePendingCause::Dependency(refusal))) => {
                        waiting.push((index, reason_of(refusal)));
                    }
                    _ => unanswered = true,
                }
            }
            if decided {
                continue;
            }
            // The registry refused a request whole, with nothing in it
            // judged. Too many documents for this registry is the one such
            // refusal a smaller request answers, and the registry does not
            // say which it was: the round is made again in requests of half
            // the size, down to one document a request.
            if report.stop == ReconcileStop::InvalidInput
                && let Some(halved) =
                    NonZeroUsize::new(options.batch_size.get().min(round.len()).div_euclid(2))
            {
                options.batch_size = halved;
                continue;
            }
            if unanswered {
                return Err(unavailable(&error));
            }
            // What these documents name is not in the registry and not in
            // the call: no other writer is waited for to bring it.
            for (index, why) in waiting {
                verdicts[index] = Some(Err(why));
            }
        }
        verdicts
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| DomainError::Internal {
                diagnostic: "a setting type was left without the registry's answer".to_owned(),
            })
    }
}

fn unavailable(error: &CanonicalError) -> DomainError {
    DomainError::dependency_unavailable("types registry", "register the setting types", error)
}

/// The registry's reason for one document, as the caller is told it.
fn reason_of(refusal: &CanonicalError) -> String {
    AdmissionFailure::from_canonical(refusal).map_or_else(
        || refusal.to_string(),
        |failure| format!("{} ({})", failure.message, failure.reason),
    )
}

#[cfg(test)]
#[path = "setting_type_registration_tests.rs"]
mod setting_type_registration_tests;

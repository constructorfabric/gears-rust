//! Candidates: what fits a kind and matches nothing stored is held, not shown, until enough distinct messages have
//! said it. A step at confidence 0.9 or more is stored at once; the signal count applies to the weaker steps.

use std::collections::HashSet;

use super::catalog::Catalog;
use crate::domain::plan::{Change, NodeKey, Plan};
use crate::domain::profile::{Candidate, Mark};

/// How many distinct messages must say something before it becomes a node of its kind.
pub const PROMOTION_SIGNALS: usize = 2;

/// The confidence from which a step is stored at once: the planner is sure, so one message is enough. A weaker step
/// waits for [`PROMOTION_SIGNALS`] distinct messages.
pub const PROMOTION_CONFIDENCE: f32 = 0.9;

/// The signal of a message said through `tool`: the tool and a digest of the whole message. The message text itself
/// is not kept, so what Admission and the checks removed from a plan is not stored again as a signal.
#[must_use]
pub fn signal(tool: &str, message: &str) -> String {
    let mut hash = toolkit_security::crypto::hash::Sha256::new();
    hash.update(message.as_bytes());
    format!("{tool}/{}", hex::encode(hash.finalize()))
}

/// Holds the entities `plan` adds, except those whose candidate the message `signal` has now taken to
/// [`PROMOTION_SIGNALS`], and the steps the planner is sure of ([`PROMOTION_CONFIDENCE`]): the plan keeps those, and
/// the candidate is gone. A held entity leaves the plan, with the
/// steps that need it: the entities it would own and the links to it. The candidates the profile holds after the
/// plan go in `plan.candidates`, when they changed.
///
/// A message is a signal once: the same message said again counts as the one signal it is.
pub fn gate(
    catalog: &Catalog,
    plan: &mut Plan,
    held: &[Candidate],
    signal: &str,
    promotion: usize,
) {
    let mut after = held.to_vec();
    let mut not_stored: HashSet<NodeKey> = HashSet::new();
    let mut kept = Vec::with_capacity(plan.steps.len());
    for step in std::mem::take(&mut plan.steps) {
        match &step.change {
            Change::AddEntity {
                key,
                owner,
                properties,
            } => {
                if owner
                    .as_ref()
                    .is_some_and(|owner| not_stored.contains(owner))
                {
                    not_stored.insert(key.clone());
                    continue;
                }
                let identity = catalog
                    .kind(&step.entity_kind)
                    .zip(properties.first())
                    .and_then(|(spec, property)| Mark::identity(spec.kind().key, &property.value));
                let Some(identity) = identity else {
                    kept.push(step);
                    continue;
                };
                let at = after.iter().position(|candidate| {
                    candidate.kind == step.entity_kind
                        && candidate.key == identity
                        && candidate.owner == *owner
                });
                let existing = at.map(|at| (at, after.remove(at)));
                let position = existing.as_ref().map(|(at, _)| *at);
                let existing = existing.map(|(_, candidate)| candidate);
                let said_before = existing
                    .as_ref()
                    .is_some_and(|candidate| candidate.signals.iter().any(|said| said == signal));
                let mut signals = existing
                    .as_ref()
                    .map(|candidate| candidate.signals.clone())
                    .unwrap_or_default();
                if !said_before {
                    signals.push(signal.to_owned());
                }
                let sure = step
                    .confidence
                    .is_some_and(|confidence| confidence >= PROMOTION_CONFIDENCE);
                if sure || signals.len() >= promotion {
                    kept.push(step);
                } else if let (true, Some(existing)) = (said_before, existing) {
                    // The same message again is the one signal it was: the candidate stays as it is.
                    not_stored.insert(key.clone());
                    after.insert(position.unwrap_or(after.len()).min(after.len()), existing);
                } else {
                    not_stored.insert(key.clone());
                    after.push(Candidate {
                        kind: step.entity_kind.clone(),
                        key: identity,
                        value: properties
                            .first()
                            .map_or(serde_json::Value::Null, |property| property.value.clone()),
                        owner: owner.clone(),
                        signals,
                    });
                }
            }
            Change::AddLink { from, to, .. }
                if not_stored.contains(from) || not_stored.contains(to) => {}
            _ => kept.push(step),
        }
    }
    plan.steps = kept;
    if after != held {
        plan.candidates = Some(after);
    }
}

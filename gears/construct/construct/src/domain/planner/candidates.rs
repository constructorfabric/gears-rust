//! Candidates: what fits a kind and matches nothing stored is held, not shown, until enough distinct messages have
//! said it.

use std::collections::HashSet;

use super::catalog::Catalog;
use crate::domain::plan::{Change, NodeKey, Plan};
use crate::domain::profile::{Candidate, Mark};

/// How many distinct messages must say something before it becomes a node of its kind.
pub const PROMOTION_SIGNALS: usize = 2;

/// The longest a signal is: the start of the message that said it.
const SIGNAL_CHARS: usize = 500;

/// The signal of a message said through `tool`: the same text the marks of forgotten nodes use.
#[must_use]
pub fn signal(tool: &str, message: &str) -> String {
    format!(
        "{tool}/{}",
        message.chars().take(SIGNAL_CHARS).collect::<String>()
    )
}

/// Holds the entities `plan` adds, except those whose candidate the message `signal` has now taken to
/// [`PROMOTION_SIGNALS`]: the plan keeps those, and the candidate is gone. A held entity leaves the plan, with the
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
                let existing = at.map(|at| after.remove(at));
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
                if signals.len() >= promotion {
                    kept.push(step);
                } else if let (true, Some(existing)) = (said_before, existing) {
                    // The same message again is the one signal it was: the candidate stays as it is.
                    not_stored.insert(key.clone());
                    after.push(existing);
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

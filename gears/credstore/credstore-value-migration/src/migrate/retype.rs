// Created: 2026-11-10 by Constructor Tech
//! The type ids of the rows (ADR-0004 renamed the base type): which mapping a run
//! works with, and what the rows' types are before anything is changed.
//!
//! Before the `activating` phase the mapping may still change (a run is simply
//! repeated with another `--type-map`); from `activating` on it is frozen, because
//! rows have been rewritten under it.

use crate::env::Env;
use crate::error::MigrationError;
use crate::report::{Out, RowRef, print_rows, say};
use crate::state::{self, Header, Phase};
use crate::types::{Resolution, TypeMap, TypePair};

/// Decides the mapping of this run and records it.
///
/// With `given` (the parsed `--type-map` file) the mapping is the given one; without it
/// the one recorded by an earlier run (none: only the built-in table). From
/// `activating` on a different mapping is refused.
///
/// # Errors
///
/// [`MigrationError::State`] for a mapping that differs from the recorded one once the
/// migration is in `activating` or later; a failing statement.
pub async fn prepare(
    env: &Env<'_>,
    header: &Header,
    given: Option<&[TypePair]>,
) -> Result<TypeMap, MigrationError> {
    let stored = state::load_type_pairs(env.db, env.backend).await?;
    let Some(given) = given else {
        return Ok(TypeMap::new(stored));
    };
    if same_pairs(&stored, given) {
        return Ok(TypeMap::new(stored));
    }
    if header.phase >= Phase::Activating {
        return Err(MigrationError::State(format!(
            "--type-map differs from the mapping this migration started with and it is already \
             in phase {}: rows have been rewritten under the old mapping; run it again without \
             --type-map (or with the original file)",
            header.phase
        )));
    }
    state::save_type_pairs(env.db, env.backend, given).await?;
    Ok(TypeMap::new(given.to_vec()))
}

fn same_pairs(a: &[TypePair], b: &[TypePair]) -> bool {
    let key = |pairs: &[TypePair]| {
        let mut ids: Vec<(String, String)> = pairs
            .iter()
            .map(|p| (p.old_id.clone(), p.new_id.clone()))
            .collect();
        ids.sort();
        ids
    };
    key(a) == key(b)
}

/// Whether the run may go on after [`check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every type is known, or the unknown ones are accepted.
    Proceed,
    /// Rows of unknown types exist and the operator has not accepted them.
    NeedsDecision,
}

/// Lists the distinct types of the snapshot and sorts them: built-in, in the
/// operator's mapping, already v2, unknown. For every unknown type the affected rows are
/// printed (tenant and reference, page by page).
///
/// # Errors
///
/// A failing statement.
pub async fn check(
    env: &Env<'_>,
    map: &TypeMap,
    accept_losses: bool,
    out: Out<'_>,
) -> Result<Outcome, MigrationError> {
    let types = state::distinct_types(env.db, env.backend).await?;
    let (mut builtin, mut operator, mut current) = (0_usize, 0_usize, 0_usize);
    let mut unknown = Vec::new();
    for ty in types {
        match map.resolve(ty) {
            Resolution::Builtin(_) => builtin += 1,
            Resolution::Operator(_) => operator += 1,
            Resolution::AlreadyNew => current += 1,
            Resolution::Unknown => unknown.push(ty),
        }
    }
    say!(
        out,
        "type ids: {builtin} built-in v1 type(s) to remap, {operator} remapped by --type-map, \
         {current} already v2, {} unknown",
        unknown.len()
    );
    for ty in &unknown {
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let page =
                state::fetch_rows_of_type(env.db, env.backend, *ty, after, env.tuning.batch_size)
                    .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.id);
            rows.extend(page.into_iter().map(|r| {
                (
                    RowRef {
                        id: r.id,
                        tenant_id: r.tenant_id,
                        reference: r.reference,
                    },
                    r.state,
                )
            }));
        }
        print_rows(out, &format!("UNKNOWN TYPE {ty}"), &rows);
    }
    if unknown.is_empty() {
        return Ok(Outcome::Proceed);
    }
    if accept_losses {
        say!(
            out,
            "The rows above keep their old type id and are unusable until it is fixed by hand."
        );
        return Ok(Outcome::Proceed);
    }
    say!(
        out,
        "Some rows have a type the tool cannot map to a v2 id. Add the type to the --type-map \
         file (`<old gts id> = <new gts id>`, a v5 UUID cannot be turned back into its id) and \
         run the same command again; or run it with --accept-losses to leave these rows with \
         their old type id, unusable until it is fixed by hand."
    );
    Ok(Outcome::NeedsDecision)
}

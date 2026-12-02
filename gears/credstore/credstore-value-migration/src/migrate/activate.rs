// Created: 2026-10-04 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! Phase `activating`: point every copied row at its new version.
//!
//! Each row is handled in its own short transaction together with its progress
//! update, so a stop at any point leaves every row either fully done or
//! untouched; a re-run does the rest.
//!
//! * copied rows: `status = 2, value_version = <the version>, version =
//!   version + 1`, only where the row is still `declared` without a version
//!   (what `m0002` left). A row that is gone, or that someone rewrote after
//!   `m0002`, is `superseded`; a row that already is active at exactly this
//!   version is done.
//! * rows without a value (`missing`, `fp_mismatch`, `unknown_fence_key`, and
//!   every row of `--discard-values`): `fallback = 2` (`none`), so the reference
//!   does not fall through to an ancestor's value; they stay `declared`.
//!
//! In the same transaction the row's `secret_type_uuid` moves from the v1 type to
//! the v2 one (built-in table, or the operator's `--type-map`), whether the row
//! gets a version or not. A row of a type that is already v2, or of an unknown
//! one, keeps its type.

use sea_orm::{ConnectionTrait, DatabaseBackend, TransactionTrait, Value};
use uuid::Uuid;

use crate::db::{ph, stmt};
use crate::env::Env;
use crate::error::MigrationError;
use crate::report::{Out, say};
use crate::state::{self, ProgressRow, RowState, states_in};
use crate::types::{Resolution, TypeMap};

const STATUS_ACTIVE: i16 = 2;
const STATUS_DECLARED: i16 = 4;
const FALLBACK_NONE: i16 = 2;

/// What happened to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// The row now points at its version, or is suppressed.
    Done,
    /// The row is no longer the one that was copied.
    Superseded,
}

/// How many rows of this run changed their type id, and how many did not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypeTally {
    /// Remapped by the built-in table.
    pub builtin: usize,
    /// Remapped by the operator's `--type-map`.
    pub operator: usize,
    /// Already carried a v2 type id.
    pub already_new: usize,
    /// Left with their old type id (unknown type).
    pub unmapped: usize,
}

impl TypeTally {
    /// Prints the counts.
    pub fn print(&self, out: Out<'_>) {
        say!(
            out,
            "type ids of the rows activated in this run: {} remapped by the built-in table, \
             {} remapped by --type-map, {} already v2, {} left unmapped (unusable until fixed \
             by hand)",
            self.builtin,
            self.operator,
            self.already_new,
            self.unmapped
        );
    }
}

/// Activates every row that is not yet.
///
/// # Errors
///
/// Any [`MigrationError`]; rows done so far stay and a re-run resumes.
pub async fn run(env: &Env<'_>, map: &TypeMap, out: Out<'_>) -> Result<TypeTally, MigrationError> {
    say!(out, "activate: pointing the rows at their new versions");
    let predicate = format!(
        "{} AND activated = FALSE",
        states_in(&[
            RowState::Copied,
            RowState::UnverifiedCopied,
            RowState::Missing,
            RowState::FpMismatch,
            RowState::UnknownFenceKey,
            RowState::Discarded,
        ])
    );
    let (mut after, mut processed, mut superseded) = (None, 0_usize, 0_usize);
    let mut tally = TypeTally::default();
    loop {
        let rows = state::fetch_rows(
            env.db,
            env.backend,
            &predicate,
            after,
            env.tuning.batch_size,
        )
        .await?;
        let Some(last) = rows.last() else { break };
        after = Some(last.id);
        for row in &rows {
            let resolution = map.resolve(row.secret_type_uuid);
            match activate_row(env, row, resolution).await {
                Ok(Applied::Done) => match resolution {
                    Resolution::Builtin(_) => tally.builtin += 1,
                    Resolution::Operator(_) => tally.operator += 1,
                    Resolution::AlreadyNew => tally.already_new += 1,
                    Resolution::Unknown => tally.unmapped += 1,
                },
                Ok(Applied::Superseded) => superseded += 1,
                Err(e) => {
                    state::record_error(env.db, env.backend, row.id, &e.to_string()).await;
                    tracing::error!(
                        id = %row.id,
                        error = %e,
                        "credstore value migration: activate stopped at this row"
                    );
                    return Err(e);
                }
            }
        }
        processed += rows.len();
        tracing::info!(
            processed,
            superseded,
            "credstore value migration: activate progress"
        );
    }
    say!(
        out,
        "activate: {processed} row(s) processed, {superseded} superseded"
    );
    Ok(tally)
}

async fn activate_row(
    env: &Env<'_>,
    row: &ProgressRow,
    resolution: Resolution,
) -> Result<Applied, MigrationError> {
    let backend = env.backend;
    let new_type = match resolution {
        Resolution::Builtin(new) | Resolution::Operator(new) => Some(new),
        Resolution::AlreadyNew | Resolution::Unknown => None,
    };
    let txn = env.db.begin().await?;
    let applied = if row.state.is_copied() {
        promote(&txn, backend, row, new_type).await?
    } else {
        suppress(&txn, backend, row.id, new_type).await?;
        Applied::Done
    };
    state::mark_activated(&txn, backend, row.id, applied == Applied::Superseded).await?;
    txn.commit().await?;
    Ok(applied)
}

/// `declared` -> `active` at the copied version, when the row is still the one
/// `m0002` left.
async fn promote(
    txn: &impl ConnectionTrait,
    backend: DatabaseBackend,
    row: &ProgressRow,
    new_type: Option<Uuid>,
) -> Result<Applied, MigrationError> {
    let version = row
        .value_version
        .as_deref()
        .ok_or_else(|| MigrationError::BadRow {
            id: row.id,
            reason: "a copied row has no value_version".to_owned(),
        })?;
    let mut values = vec![version.into(), row.id.into()];
    let type_clause = type_clause(backend, new_type, &mut values);
    let sql = format!(
        "UPDATE credstore_secrets SET status = {STATUS_ACTIVE}, value_version = {}, \
         version = version + 1{type_clause} WHERE id = {} AND status = {STATUS_DECLARED} \
         AND value_version IS NULL",
        ph(backend, 1),
        ph(backend, 2)
    );
    let changed = txn
        .execute_raw(stmt(backend, &sql, values))
        .await?
        .rows_affected();
    if changed == 1 {
        return Ok(Applied::Done);
    }
    // Not declared any more: gone, rewritten, or already done by a previous run.
    match current(txn, backend, row.id).await? {
        Some((STATUS_ACTIVE, Some(v))) if v == version => Ok(Applied::Done),
        _ => Ok(Applied::Superseded),
    }
}

/// `, secret_type_uuid = $n` appended to an `UPDATE` when the row changes its
/// type; the value is pushed to `values`.
fn type_clause(
    backend: DatabaseBackend,
    new_type: Option<Uuid>,
    values: &mut Vec<Value>,
) -> String {
    match new_type {
        Some(new) => {
            values.push(new.into());
            format!(", secret_type_uuid = {}", ph(backend, values.len()))
        }
        None => String::new(),
    }
}

/// `fallback = none` for a row that ends up without a value.
async fn suppress(
    txn: &impl ConnectionTrait,
    backend: DatabaseBackend,
    id: Uuid,
    new_type: Option<Uuid>,
) -> Result<(), MigrationError> {
    let mut values = vec![id.into()];
    let type_clause = type_clause(backend, new_type, &mut values);
    let sql = format!(
        "UPDATE credstore_secrets SET fallback = {FALLBACK_NONE}{type_clause} WHERE id = {} \
         AND status = {STATUS_DECLARED} AND value_version IS NULL",
        ph(backend, 1)
    );
    // No row changed: the row is gone or was rewritten, and there is nothing to suppress.
    txn.execute_raw(stmt(backend, &sql, values)).await?;
    Ok(())
}

/// `(status, value_version)` of the gear row, `None` when it is gone.
async fn current(
    txn: &impl ConnectionTrait,
    backend: DatabaseBackend,
    id: Uuid,
) -> Result<Option<(i16, Option<String>)>, MigrationError> {
    let sql = format!(
        "SELECT status, value_version FROM credstore_secrets WHERE id = {}",
        ph(backend, 1)
    );
    let Some(row) = txn
        .query_one_raw(stmt(backend, &sql, vec![id.into()]))
        .await?
    else {
        return Ok(None);
    };
    Ok(Some((
        row.try_get("", "status")?,
        row.try_get("", "value_version")?,
    )))
}

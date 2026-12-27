//! The stored answers of requests with an `Idempotency-Key`, for the adapters of
//! groups, of members and of group deletions.
//!
//! A row of `user_group_operations` with a replay key is an answer. One without is a
//! deletion of a group and belongs to `user_group_deletion.rs`.

use sea_orm::{ActiveValue, ColumnTrait, Condition, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, DbTx, SecureDeleteExt, SecureEntityExt, SecureInsertExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::helpers::{TxError, map_scope_to_tx};
use super::user_group::group_not_found;
use crate::domain::error::{DomainError, UserGroupConflictReason};
use crate::domain::user_group::replay::{
    ANSWER_LIFETIME, KeyedOperation, RequestIdentity, StoredAnswer,
};
use crate::infra::storage::entity::user_group_operations;

/// `user_group_operations.state` of a stored answer and of a deletion that is
/// over.
pub(super) const COMPLETED: i16 = 1;

/// The answer to give again, if the request is a repeated one. `None` lets the
/// write go on, and [`store_answer`] finds the key free.
///
/// # Errors
///
/// The errors of [`read_answer`].
pub(super) async fn find_answer(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    tenant_id: Uuid,
    replay: Option<&RequestIdentity>,
) -> Result<Option<StoredAnswer>, TxError> {
    let Some(request) = replay else {
        return Ok(None);
    };
    match look_up(tx, scope, tenant_id, request).await? {
        LookedUp::Answer(answer) => return Ok(Some(answer)),
        // Nearly every request with a key is a new one, and this one more statement
        // would hold up the tenant.
        LookedUp::Nothing => {}
        LookedUp::Expired => delete_expired_answer(tx, tenant_id, request).await?,
    }
    Ok(None)
}

/// Look up the answer to `request`. It only reads, so a read transaction can
/// call it too: an expired answer counts as absent and stays where it is.
///
/// `scope` is what the caller may do with this operation now. An answer tells the
/// name of its group, so the scope must still cover that group. The row has the id,
/// so this works for a group that is deleted by now, too.
///
/// # Errors
///
/// * [`DomainError::UserGroupConflict`] when the caller has used the key for a
///   request with another payload.
/// * [`DomainError::UserGroupNotFound`] when `scope` does not cover the group.
pub(super) async fn read_answer(
    runner: &impl DBRunner,
    scope: &AccessScope,
    tenant_id: Uuid,
    request: &RequestIdentity,
) -> Result<Option<StoredAnswer>, TxError> {
    Ok(match look_up(runner, scope, tenant_id, request).await? {
        LookedUp::Answer(answer) => Some(answer),
        LookedUp::Nothing | LookedUp::Expired => None,
    })
}

/// What is stored under the key of a request.
enum LookedUp {
    Nothing,
    Expired,
    Answer(StoredAnswer),
}

async fn look_up(
    runner: &impl DBRunner,
    scope: &AccessScope,
    tenant_id: Uuid,
    request: &RequestIdentity,
) -> Result<LookedUp, TxError> {
    let stored = user_group_operations::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .filter(request_key(tenant_id, request))
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    let Some(stored) = stored else {
        return Ok(LookedUp::Nothing);
    };
    if !still_counts(&stored) {
        return Ok(LookedUp::Expired);
    }
    if stored.payload_hash.as_deref() != Some(request.payload_hash.as_slice()) {
        return Err(DomainError::UserGroupConflict {
            reason: UserGroupConflictReason::KeyReused,
            detail: "the Idempotency-Key belongs to a request with another body or another \
                     expected version"
                .to_owned(),
        }
        .into());
    }
    if !covers(runner, scope, &stored).await? {
        return Err(not_visible_any_more(request.operation, stored.group_id).into());
    }
    let answer = stored.response.unwrap_or_default();
    let answer = serde_json::from_value(answer).map_err(|err| {
        DomainError::internal(format!(
            "user_group_operations.response of {} cannot be read: {err}",
            stored.operation_id
        ))
    })?;
    Ok(LookedUp::Answer(answer))
}

/// Whether `scope` covers the group of the stored answer.
async fn covers(
    runner: &impl DBRunner,
    scope: &AccessScope,
    stored: &user_group_operations::Model,
) -> Result<bool, TxError> {
    let this = user_group_operations::Column::OperationId.eq(stored.operation_id);
    let covered = user_group_operations::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(Condition::all().add(this))
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(covered.is_some())
}

/// The refusal of a repeated request about a group that the caller cannot see any
/// more. For a request that names its group it is the one that a new request gets.
fn not_visible_any_more(operation: KeyedOperation, group_id: Uuid) -> DomainError {
    match operation {
        KeyedOperation::CreateGroup => DomainError::UserGroupNotFound {
            detail: "the user group that this request has created is not visible any more"
                .to_owned(),
            resource: group_id.to_string(),
        },
        KeyedOperation::RenameGroup(_)
        | KeyedOperation::DeleteGroup(_)
        | KeyedOperation::AddMember { .. }
        | KeyedOperation::RemoveMember { .. } => group_not_found(group_id),
    }
}

/// Whether the row has not expired. The sweep may not have come to it yet.
pub(super) fn still_counts(row: &user_group_operations::Model) -> bool {
    let now = OffsetDateTime::now_utc();
    row.expires_at.is_none_or(|expiry| expiry > now)
}

/// Delete the answer to `request` if it has expired. Its row holds the key, so
/// a new answer could not be stored beside it.
async fn delete_expired_answer(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    request: &RequestIdentity,
) -> Result<(), TxError> {
    let expired = user_group_operations::Column::ExpiresAt.lte(OffsetDateTime::now_utc());
    user_group_operations::Entity::delete_many()
        .filter(request_key(tenant_id, request).add(expired))
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// The columns of `ux_user_group_operations_replay`.
pub(super) fn request_key(tenant_id: Uuid, request: &RequestIdentity) -> Condition {
    let RequestIdentity { caller, .. } = request;
    Condition::all()
        .add(user_group_operations::Column::TenantId.eq(tenant_id))
        .add(user_group_operations::Column::ActorId.eq(caller.subject_id))
        .add(user_group_operations::Column::ActorTenantId.eq(caller.subject_tenant_id))
        .add(user_group_operations::Column::Operation.eq(request.operation.name()))
        .add(user_group_operations::Column::Target.eq(request.operation.target()))
        .add(user_group_operations::Column::ReplayKey.eq(&request.key))
}

/// Store the answer to a request about the group. `answer` is made only if the
/// request has a key.
pub(super) async fn store_answer(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    replay: Option<&RequestIdentity>,
    group_id: Uuid,
    answer: impl FnOnce() -> StoredAnswer + Send,
) -> Result<(), TxError> {
    let Some(request) = replay else {
        return Ok(());
    };
    let answer = answer();
    let monitor_id = match &answer {
        StoredAnswer::Deletion(result) => Some(result.operation_id()),
        StoredAnswer::Group(_) | StoredAnswer::Member => None,
    };
    let RequestIdentity { caller, .. } = request;
    let now = OffsetDateTime::now_utc();
    let row = user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(tenant_id),
        group_id: ActiveValue::Set(group_id),
        operation: ActiveValue::Set(request.operation.name().to_owned()),
        target: ActiveValue::Set(request.operation.target()),
        actor_id: ActiveValue::Set(caller.subject_id),
        actor_type: ActiveValue::Set(caller.subject_type.clone()),
        actor_tenant_id: ActiveValue::Set(caller.subject_tenant_id),
        correlation_id: ActiveValue::Set(None),
        replay_key: ActiveValue::Set(Some(request.key.clone())),
        payload_hash: ActiveValue::Set(Some(request.payload_hash.to_vec())),
        state: ActiveValue::Set(COMPLETED),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(Some(answer_to_json(&answer)?)),
        monitor_id: ActiveValue::Set(monitor_id),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(Some(now + ANSWER_LIFETIME)),
    };
    insert_operation(tx, tenant_id, row).await
}

pub(super) fn answer_to_json(answer: &StoredAnswer) -> Result<serde_json::Value, DomainError> {
    serde_json::to_value(answer)
        .map_err(|err| DomainError::internal(format!("an answer cannot be written: {err}")))
}

/// Store a row of `user_group_operations` that belongs to this tenant.
pub(super) async fn insert_operation(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    row: user_group_operations::ActiveModel,
) -> Result<(), TxError> {
    user_group_operations::Entity::insert(row)
        .secure()
        .scope_unchecked(&AccessScope::for_tenant(tenant_id))
        .map_err(map_scope_to_tx)?
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "user_group_replay_tests.rs"]
mod user_group_replay_tests;

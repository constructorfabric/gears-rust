#![allow(clippy::expect_used)]

use sea_orm::{ActiveValue, DbErr, EntityTrait};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::{ScopeError, SecureEntityExt, secure_insert};
use toolkit_db::{ConnectOpts, connect_db};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{COMPLETED, StoredRequest, map_group_write_err, read_request};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::replay::{RequestIdentity, StoredAnswer, collection_path};
use crate::infra::storage::entity::user_group_operations;
use crate::infra::storage::repo_impl::AmDbProvider;
use crate::infra::storage::repo_impl::helpers::TxError;

fn map(message: &str) -> TxError {
    map_group_write_err(ScopeError::Db(DbErr::Custom(message.to_owned())))
}

#[test]
fn a_violation_of_the_name_index_means_the_name_is_taken() {
    for message in [
        "duplicate key value violates unique constraint \"ux_user_groups_name_key\"",
        "UNIQUE constraint failed: user_groups.tenant_id, user_groups.name_key",
    ] {
        let TxError::Domain(DomainError::UserGroupConflict { reason, .. }) = map(message) else {
            panic!("{message} must be a user-group conflict");
        };
        assert_eq!(reason, "GROUP_NAME_TAKEN");
    }
}

#[test]
fn any_other_violation_keeps_its_database_error() {
    for message in [
        "duplicate key value violates unique constraint \"ux_user_groups_id\"",
        "UNIQUE constraint failed: user_groups.id",
        "null value in column \"name_key\" violates not-null constraint",
    ] {
        assert!(matches!(map(message), TxError::Db(_)), "{message}");
    }
}

// ---- What is stored for a request -----------------------------------------

const TENANT: Uuid = Uuid::from_u128(0xA);
const UNFINISHED: i16 = 0;

/// A create with `name` as its body, always with the same key.
fn request(name: &str) -> RequestIdentity {
    let caller = AuditActor {
        subject_id: Uuid::from_u128(0xCAFE),
        subject_type: None,
        subject_tenant_id: TENANT,
    };
    let path = collection_path(TENANT);
    let body = json!({ "name": name });
    RequestIdentity::new(caller, "POST", path, "k".to_owned(), &body, None).expect("a valid key")
}

fn answer() -> StoredAnswer {
    StoredAnswer {
        status: 201,
        etag: None,
        location: None,
        body: None,
    }
}

async fn database() -> AmDbProvider {
    let opts = ConnectOpts {
        // Each connection to `:memory:` has a database of its own.
        max_conns: Some(1),
        ..ConnectOpts::default()
    };
    let db = connect_db("sqlite::memory:", opts).await.expect("connect");
    let migrations = <crate::Migrator as sea_orm_migration::MigratorTrait>::migrations();
    run_migrations_for_testing(&db, migrations)
        .await
        .expect("migrate");
    AmDbProvider::new(db)
}

/// Store a row for `request("Night shift")`.
async fn store(db: &AmDbProvider, state: i16, expires_at: Option<OffsetDateTime>) {
    let RequestIdentity {
        caller,
        method,
        target_path,
        key,
        payload_hash,
    } = request("Night shift");
    let now = OffsetDateTime::now_utc();
    let response = (state == COMPLETED).then(|| serde_json::to_value(answer()).expect("JSON"));
    let row = user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(TENANT),
        group_id: ActiveValue::Set(None),
        target_path: ActiveValue::Set(target_path),
        actor_id: ActiveValue::Set(caller.subject_id),
        actor_type: ActiveValue::Set(None),
        actor_tenant_id: ActiveValue::Set(caller.subject_tenant_id),
        method: ActiveValue::Set(method.to_owned()),
        replay_key: ActiveValue::Set(Some(key)),
        payload_hash: ActiveValue::Set(Some(payload_hash.to_vec())),
        state: ActiveValue::Set(state),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(response),
        monitor_id: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(expires_at),
    };
    let conn = db.conn().expect("conn");
    secure_insert::<user_group_operations::Entity>(row, &AccessScope::allow_all(), &conn)
        .await
        .expect("insert operation");
}

#[tokio::test]
async fn the_read_tells_no_answer_an_answer_and_an_unfinished_request_apart() {
    let now = OffsetDateTime::now_utc();
    for (case, row, expected) in [
        ("no row", None, StoredRequest::Absent),
        (
            "an answer",
            Some((COMPLETED, Some(now + Duration::hours(1)))),
            StoredRequest::Answered(answer()),
        ),
        (
            "an expired answer",
            Some((COMPLETED, Some(now))),
            StoredRequest::Absent,
        ),
        (
            "an unfinished request",
            Some((UNFINISHED, None)),
            StoredRequest::Unfinished,
        ),
    ] {
        let db = database().await;
        if let Some((state, expires_at)) = row {
            store(&db, state, expires_at).await;
        }

        let conn = db.conn().expect("conn");
        let found = read_request(&conn, TENANT, &request("Night shift"))
            .await
            .expect(case);

        assert_eq!(found, expected, "{case}");
        // A read deletes nothing, also not an expired answer.
        let rows = user_group_operations::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .count(&conn)
            .await
            .expect("count");
        assert_eq!(rows, u64::from(row.is_some()), "{case}");
    }
}

#[tokio::test]
async fn a_key_with_another_payload_is_refused_whether_the_request_is_finished_or_not() {
    let expiry = OffsetDateTime::now_utc() + Duration::hours(1);
    for (state, expires_at) in [(COMPLETED, Some(expiry)), (UNFINISHED, None)] {
        let db = database().await;
        store(&db, state, expires_at).await;

        let conn = db.conn().expect("conn");
        let found = read_request(&conn, TENANT, &request("Day shift")).await;

        let Err(TxError::Domain(DomainError::UserGroupConflict { reason, .. })) = found else {
            panic!("state {state}: expected a conflict, got {found:?}");
        };
        assert_eq!(reason, "IDEMPOTENCY_KEY_REUSED");
    }
}

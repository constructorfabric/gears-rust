#![allow(clippy::expect_used)]

use sea_orm::{ActiveValue, DbErr, EntityTrait};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::{ScopeError, SecureEntityExt, secure_insert};
use toolkit_db::{ConnectOpts, connect_db};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{COMPLETED, map_group_write_err, read_answer};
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
    StoredAnswer::no_content()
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

/// Store the answer to `request("Night shift")`.
async fn store(db: &AmDbProvider, expires_at: OffsetDateTime) {
    let RequestIdentity {
        caller,
        method,
        target_path,
        key,
        payload_hash,
    } = request("Night shift");
    let now = OffsetDateTime::now_utc();
    let response = serde_json::to_value(answer()).expect("JSON");
    let row = user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(TENANT),
        group_id: ActiveValue::Set(None),
        target_path: ActiveValue::Set(target_path),
        actor_id: ActiveValue::Set(caller.subject_id),
        actor_type: ActiveValue::Set(None),
        actor_tenant_id: ActiveValue::Set(caller.subject_tenant_id),
        method: ActiveValue::Set(method.to_owned()),
        correlation_id: ActiveValue::Set(None),
        replay_key: ActiveValue::Set(Some(key)),
        payload_hash: ActiveValue::Set(Some(payload_hash.to_vec())),
        state: ActiveValue::Set(COMPLETED),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(Some(response)),
        monitor_id: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(Some(expires_at)),
    };
    let conn = db.conn().expect("conn");
    secure_insert::<user_group_operations::Entity>(row, &AccessScope::allow_all(), &conn)
        .await
        .expect("insert operation");
}

#[tokio::test]
async fn an_answer_counts_until_it_expires_and_a_read_deletes_none() {
    let now = OffsetDateTime::now_utc();
    for (case, expires_at, expected) in [
        ("no row", None, None),
        ("an answer", Some(now + Duration::hours(1)), Some(answer())),
        ("an expired answer", Some(now), None),
    ] {
        let db = database().await;
        if let Some(expires_at) = expires_at {
            store(&db, expires_at).await;
        }

        let conn = db.conn().expect("conn");
        let found = read_answer(&conn, TENANT, &request("Night shift"))
            .await
            .expect(case);

        assert_eq!(found, expected, "{case}");
        let rows = user_group_operations::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .count(&conn)
            .await
            .expect("count");
        assert_eq!(rows, u64::from(expires_at.is_some()), "{case}");
    }
}

#[tokio::test]
async fn a_key_with_another_payload_is_refused() {
    let db = database().await;
    store(&db, OffsetDateTime::now_utc() + Duration::hours(1)).await;

    let conn = db.conn().expect("conn");
    let found = read_answer(&conn, TENANT, &request("Day shift")).await;

    let Err(TxError::Domain(DomainError::UserGroupConflict { reason, .. })) = found else {
        panic!("expected a conflict, got {found:?}");
    };
    assert_eq!(reason, "IDEMPOTENCY_KEY_REUSED");
}

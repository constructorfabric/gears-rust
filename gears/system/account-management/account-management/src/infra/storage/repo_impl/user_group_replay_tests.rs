#![allow(clippy::expect_used)]

use sea_orm::{ActiveValue, EntityTrait};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::{SecureEntityExt, secure_insert};
use toolkit_db::{ConnectOpts, connect_db};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{COMPLETED, read_answer};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::replay::{KeyedOperation, RequestIdentity, StoredAnswer};
use crate::infra::storage::entity::user_group_operations;
use crate::infra::storage::repo_impl::AmDbProvider;
use crate::infra::storage::repo_impl::helpers::TxError;

const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0x1);
const CREATE: KeyedOperation = KeyedOperation::CreateGroup;

/// A create with `name` as its body, always with the same key.
fn request(name: &str) -> RequestIdentity {
    let caller = AuditActor {
        subject_id: Uuid::from_u128(0xCAFE),
        subject_type: None,
        subject_tenant_id: TENANT,
    };
    let body = json!({ "name": name });
    RequestIdentity::new(caller, CREATE, "k".to_owned(), &body, None).expect("a valid key")
}

fn answer() -> StoredAnswer {
    StoredAnswer::Member
}

fn stored_form() -> serde_json::Value {
    serde_json::to_value(answer()).expect("JSON")
}

fn in_an_hour() -> OffsetDateTime {
    OffsetDateTime::now_utc() + Duration::hours(1)
}

fn everything() -> AccessScope {
    AccessScope::allow_all()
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
async fn store(db: &AmDbProvider, response: serde_json::Value, expires_at: OffsetDateTime) {
    let RequestIdentity {
        caller,
        operation,
        key,
        payload_hash,
    } = request("Night shift");
    let now = OffsetDateTime::now_utc();
    let row = user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(TENANT),
        group_id: ActiveValue::Set(GROUP),
        operation: ActiveValue::Set(operation.name().to_owned()),
        target: ActiveValue::Set(operation.target()),
        actor_id: ActiveValue::Set(caller.subject_id),
        actor_type: ActiveValue::Set(None),
        actor_tenant_id: ActiveValue::Set(caller.subject_tenant_id),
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
            store(&db, stored_form(), expires_at).await;
        }

        let conn = db.conn().expect("conn");
        let found = read_answer(&conn, &everything(), TENANT, &request("Night shift"))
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
    store(&db, stored_form(), in_an_hour()).await;

    let conn = db.conn().expect("conn");
    let found = read_answer(&conn, &everything(), TENANT, &request("Day shift")).await;

    let Err(TxError::Domain(DomainError::UserGroupConflict { reason, .. })) = found else {
        panic!("expected a conflict, got {found:?}");
    };
    assert_eq!(reason.as_wire(), "IDEMPOTENCY_KEY_REUSED");
}

/// An older release reads what a newer one has stored, for example after a
/// rollback. The error says where the row is and what is wrong with it.
#[tokio::test]
async fn an_answer_that_cannot_be_read_names_the_part_that_is_wrong() {
    for (stored, wrong) in [
        (
            json!({ "group": { "id": GROUP } }),
            "missing field `tenant_id`",
        ),
        (json!("archived"), "unknown variant `archived`"),
        (json!(null), "user_group_operations.response"),
    ] {
        let db = database().await;
        store(&db, stored, in_an_hour()).await;

        let conn = db.conn().expect("conn");
        let found = read_answer(&conn, &everything(), TENANT, &request("Night shift")).await;

        let Err(TxError::Domain(DomainError::Internal { diagnostic, .. })) = found else {
            panic!("expected an internal error, got {found:?}");
        };
        assert!(diagnostic.contains(wrong), "{diagnostic}");
    }
}

/// The answer has the name of the group, so whoever cannot see the group any more
/// does not get it.
#[tokio::test]
async fn an_answer_is_only_for_a_caller_whose_scope_covers_the_group() {
    let db = database().await;
    store(&db, stored_form(), in_an_hour()).await;
    let conn = db.conn().expect("conn");
    let request = request("Night shift");

    for scope in [
        AccessScope::for_tenant(TENANT),
        AccessScope::for_resource(GROUP),
    ] {
        let found = read_answer(&conn, &scope, TENANT, &request).await;
        assert_eq!(found.expect("covered"), Some(answer()));
    }
    for scope in [
        AccessScope::for_tenant(Uuid::from_u128(0xB)),
        AccessScope::for_resource(Uuid::from_u128(0x2)),
        AccessScope::deny_all(),
    ] {
        let found = read_answer(&conn, &scope, TENANT, &request).await;
        let Err(TxError::Domain(DomainError::UserGroupNotFound { detail, resource })) = found
        else {
            panic!("expected UserGroupNotFound, got {found:?}");
        };
        assert_eq!(
            detail,
            "the user group that this request has created is not visible any more"
        );
        assert_eq!(resource, GROUP.to_string());
    }
}

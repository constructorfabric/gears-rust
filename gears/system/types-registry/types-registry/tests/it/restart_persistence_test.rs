//! Persistence across closing and reopening the database connection pool.
//!
//! No new process and no `TypesRegistryGear::init`: the database is a real file, and
//! the `RegistryService`, `DBProvider`, pool and connections are dropped between
//! phases; phase two reopens the file and re-runs the test migration path. Full
//! startup seeding is verified in T31; full process restart is verified in T41.
//!
//! The comparison is on whole `Model` values rather than a hand-picked column list,
//! over all eight tables written by one Type Schema followed by one Instance
//! (including the operation audit trail), each query in primary-key order.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use types_registry::domain::selection::FieldSelection;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;
use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt};
use toolkit_db::{DbError, legacy::DBProvider};
use toolkit_gts::gts_id;

use types_registry::config::TypesRegistryConfig;
use types_registry::domain::admission::{Accepted, Candidate, OperationDispatch, SubmitRequest};
use types_registry::domain::enums::OperationStatus;
use types_registry::domain::policy::RegistrationPolicy;
use types_registry::domain::registry_service::{EntityKey, RegistryService, ServiceError};
use types_registry::infra::storage::entity::enums as storage_enums;
use types_registry::infra::storage::entity::{
    entity, instance, instance_revision, operation, operation_item, type_schema,
    type_schema_revision, version_family,
};

use crate::common;
use common::{TestDir, allow_all, doc, stores, test_db, test_db_file};

const BOOT: OffsetDateTime = datetime!(2026-08-18 09:15:30 UTC);
const CF_TYPE: &str = gts_id!("cf.core.example.type.v1~");
const CF_INSTANCE: &str = gts_id!("cf.core.example.type.v1~cf.core.example.first.v1");

fn schema(gts_id: &str) -> Value {
    json!({
        "$id": format!("gts://{gts_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {
            "name": { "type": "string" },
            "size": { "type": "integer" },
        },
    })
}

/// The database-backed dependencies, with no dispatch: this test drives
/// admission itself so it can also reproduce an acceptance that was never
/// admitted. It constructs the service directly and does not exercise the gear's
/// boot sequence.
fn service(db: &Arc<DBProvider<DbError>>) -> RegistryService {
    let dispatch: Arc<dyn OperationDispatch> = Arc::new(common::NoDispatch);
    RegistryService::new(
        db.db(),
        stores(),
        RegistrationPolicy::default(),
        TypesRegistryConfig::default(),
        dispatch,
        common::metrics(),
    )
}

/// Accept and admit in one step, as a delivered outbox message would.
async fn submit_admitted(
    svc: &RegistryService,
    request: &SubmitRequest,
    now: OffsetDateTime,
) -> Result<Accepted, ServiceError> {
    let accepted = svc.submit(common::caller(), request, now).await?;
    if !accepted.terminal() {
        svc.admit(accepted.operation_id, now).await?;
    }
    Ok(accepted)
}

/// All durable state written by the Type Schema and Instance submissions. Whole
/// rows make the no-write assertion sensitive to updates as well as inserts.
#[derive(Debug, PartialEq, Eq)]
struct DurableState {
    operations: Vec<operation::Model>,
    operation_items: Vec<operation_item::Model>,
    families: Vec<version_family::Model>,
    entities: Vec<entity::Model>,
    schema_revisions: Vec<type_schema_revision::Model>,
    schemas: Vec<type_schema::Model>,
    instance_revisions: Vec<instance_revision::Model>,
    instances: Vec<instance::Model>,
}

async fn read_durable_state(db: &Arc<DBProvider<DbError>>) -> DurableState {
    let provider: DBProvider<DbError> = DBProvider::new(db.db());
    let conn = provider.conn().expect("conn");
    let scope = allow_all();
    DurableState {
        operations: operation::Entity::find()
            .order_by_asc(operation::Column::Id)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("operations"),
        operation_items: operation_item::Entity::find()
            .order_by_asc(operation_item::Column::Id)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("operation items"),
        families: version_family::Entity::find()
            .order_by_asc(version_family::Column::Id)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("families"),
        entities: entity::Entity::find()
            .order_by_asc(entity::Column::Id)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("entities"),
        schema_revisions: type_schema_revision::Entity::find()
            .order_by_asc(type_schema_revision::Column::EntityId)
            .order_by_asc(type_schema_revision::Column::RevisionNo)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("schema revisions"),
        schemas: type_schema::Entity::find()
            .order_by_asc(type_schema::Column::EntityId)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("current schemas"),
        instance_revisions: instance_revision::Entity::find()
            .order_by_asc(instance_revision::Column::EntityId)
            .order_by_asc(instance_revision::Column::RevisionNo)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("instance revisions"),
        instances: instance::Entity::find()
            .order_by_asc(instance::Column::EntityId)
            .secure()
            .scope_with(&scope)
            .all(&conn)
            .await
            .expect("current instances"),
    }
}

fn submission(key: &str, gts_id: &str, content: Value) -> SubmitRequest {
    SubmitRequest {
        idempotency_key: Some(key.to_owned()),
        dry_run: false,
        candidates: vec![Candidate {
            gts_id: gts_id.to_owned(),
            content: Some(content),
            expected_resource_version: None,
            force: false,
        }],
    }
}

#[tokio::test]
async fn a_schema_and_instance_survive_database_reopen() {
    let dir = TestDir::new("tr-reopen");
    let path = dir.path().join("registry.db");

    // ---------------------------------------------------------------- boot one
    let authored_schema = schema(CF_TYPE);
    let authored_instance = json!({ "name": "first", "size": 7 });
    let (before, schema_operation_id, instance_operation_id) = {
        let db = test_db_file(&path).await;
        let svc = service(&db);
        let accepted_schema = submit_admitted(
            &svc,
            &submission("reopen-schema", CF_TYPE, authored_schema.clone()),
            BOOT,
        )
        .await
        .expect("schema accepted");
        let accepted_instance = submit_admitted(
            &svc,
            &submission("reopen-instance", CF_INSTANCE, authored_instance.clone()),
            BOOT,
        )
        .await
        .expect("instance accepted");

        for operation_id in [accepted_schema.operation_id, accepted_instance.operation_id] {
            let op = svc
                .operation(common::caller(), operation_id)
                .await
                .expect("read operation")
                .expect("the operation exists");
            assert_eq!(op.status, OperationStatus::Completed);
        }

        let before = read_durable_state(&db).await;
        assert_eq!(before.operations.len(), 2);
        assert_eq!(before.operation_items.len(), 2);
        assert_eq!(before.entities.len(), 2);
        assert_eq!(before.schema_revisions.len(), 1);
        assert_eq!(before.schemas.len(), 1);
        assert_eq!(before.instance_revisions.len(), 1);
        assert_eq!(before.instances.len(), 1);
        // The artifacts are materialized at admission (D3), not on first read —
        // otherwise the whole comparison below would be vacuous.
        let current = &before.schemas[0];
        assert!(!current.resolved_schema.is_empty());
        assert!(!current.effective_traits.is_empty());
        assert!(!current.effective_traits_schema.is_empty());
        assert!(!current.resolution_fingerprint.is_empty());

        (
            before,
            accepted_schema.operation_id,
            accepted_instance.operation_id,
        )
    }; // the service, the provider, its pool and every connection drop here

    // ---------------------------------------------------------------- boot two
    // A brand-new provider over the same file. `test_db_file` re-runs the
    // test migration path, which this asserts is safe over populated state.
    let db = test_db_file(&path).await;
    let after = read_durable_state(&db).await;

    assert_eq!(
        after, before,
        "reopening the database must not change any durable registration state"
    );

    let schema_uuid = before
        .entities
        .iter()
        .find(|row| row.gts_id == CF_TYPE)
        .expect("the schema entity row")
        .gts_uuid;

    // Readable through a fresh service, not just by direct table reads. The Type
    // Schema is checked through both key forms; the Instance exercises its own
    // current-state branch and two separate tables.
    let svc = service(&db);
    let schema_by_id = svc
        .entity(
            common::caller(),
            &EntityKey::parse(CF_TYPE),
            FieldSelection::full(),
        )
        .await
        .expect("read by identifier")
        .expect("the schema survived");
    let schema_by_uuid = svc
        .entity(
            common::caller(),
            &EntityKey::parse(&schema_uuid.to_string()),
            FieldSelection::full(),
        )
        .await
        .expect("read by Registry Reference")
        .expect("the schema survived");
    let instance_by_id = svc
        .entity(
            common::caller(),
            &EntityKey::parse(CF_INSTANCE),
            FieldSelection::full(),
        )
        .await
        .expect("read Instance by identifier")
        .expect("the Instance survived");

    assert_eq!(schema_by_id.gts_id, CF_TYPE);
    assert_eq!(schema_by_id.gts_uuid, schema_uuid);
    assert_eq!(schema_by_id.origin.map(|o| o.resource_version), Some(1));
    assert_eq!(schema_by_uuid.gts_uuid, schema_by_id.gts_uuid);
    assert_eq!(schema_by_uuid.gts_id, schema_by_id.gts_id);

    assert_eq!(
        doc(schema_by_id.content.as_deref()).as_ref(),
        Some(&authored_schema)
    );
    let stored_raw: Value =
        serde_json::from_str(&after.schema_revisions[0].raw_schema).expect("raw_schema is JSON");
    assert_eq!(stored_raw, authored_schema);

    // The artifacts are served verbatim: the stored canonical text, byte for byte.
    let persisted_schema = &after.schemas[0];
    assert_eq!(
        schema_by_id.resolved_schema.as_deref().map(RawValue::get),
        Some(persisted_schema.resolved_schema.as_str()),
    );
    assert_eq!(
        schema_by_id.effective_traits.as_deref().map(RawValue::get),
        Some(persisted_schema.effective_traits.as_str()),
    );
    assert_eq!(
        schema_by_id
            .effective_traits_schema
            .as_deref()
            .map(RawValue::get),
        Some(persisted_schema.effective_traits_schema.as_str()),
    );

    assert_eq!(instance_by_id.gts_id, CF_INSTANCE);
    assert_eq!(instance_by_id.origin.map(|o| o.resource_version), Some(1));
    assert_eq!(
        doc(instance_by_id.content.as_deref()).as_ref(),
        Some(&authored_instance)
    );
    assert!(instance_by_id.resolved_schema.is_none());
    assert!(instance_by_id.effective_traits.is_none());
    assert!(instance_by_id.effective_traits_schema.is_none());

    for (operation_id, gts_id) in [
        (schema_operation_id, CF_TYPE),
        (instance_operation_id, CF_INSTANCE),
    ] {
        let op = svc
            .operation(common::caller(), operation_id)
            .await
            .expect("read operation")
            .expect("the operation survived");
        assert_eq!(op.status, OperationStatus::Completed);
        assert_eq!(op.items.len(), 1);
        assert_eq!(op.items[0].key.gts_id(), Some(gts_id));
    }

    // The idempotency record is durable too. Comparing all eight tables proves
    // that a terminal replay after reopen neither inserts nor updates anything.
    let replay = submit_admitted(
        &svc,
        &submission("reopen-schema", CF_TYPE, authored_schema),
        BOOT,
    )
    .await
    .expect("the stored operation is replayable");
    assert!(replay.replayed);
    assert!(replay.terminal());
    assert_eq!(replay.operation_id, schema_operation_id);
    assert_eq!(read_durable_state(&db).await, after);

    drop(svc);
    drop(db);
}

/// A process that dies between acceptance and admission leaves a committed,
/// non-terminal operation. The first phase manufactures exactly that state; the
/// second proves it survives a reopen, that the same key still resolves to it
/// rather than accepting a second one, and that admitting it completes it — which
/// is what a redelivered outbox message does in production.
#[tokio::test]
async fn a_nonterminal_operation_survives_reopen_and_completes_when_admitted() {
    let dir = TestDir::new("tr-reopen-resume");
    let path = dir.path().join("registry.db");

    let authored = schema(CF_TYPE);
    let accepted_id = {
        let db = test_db_file(&path).await;
        let accepted = service(&db)
            .submit(
                common::caller(),
                &submission("resume-key", CF_TYPE, authored.clone()),
                BOOT,
            )
            .await
            .expect("accepted");
        assert!(!accepted.replayed);
        assert!(!accepted.terminal());

        // The state the crash leaves behind: acceptance and its item committed,
        // while admission wrote no entity state.
        let pending = read_durable_state(&db).await;
        assert_eq!(pending.operations.len(), 1);
        assert_eq!(pending.operation_items.len(), 1);
        assert_eq!(
            pending.operations[0].status,
            storage_enums::OperationStatus::Pending,
        );
        assert_eq!(
            pending.operation_items[0].status,
            storage_enums::OperationItemStatus::Pending,
        );
        assert!(pending.entities.is_empty(), "admission never ran");
        accepted.operation_id
    };

    // ---------------------------------------------------------------- boot two
    let db = test_db_file(&path).await;
    let svc = service(&db);
    let replay = svc
        .submit(
            common::caller(),
            &submission("resume-key", CF_TYPE, authored.clone()),
            BOOT,
        )
        .await
        .expect("the retry is accepted");

    assert!(
        replay.replayed,
        "the same key resolves to the same operation"
    );
    assert_eq!(replay.operation_id, accepted_id);
    assert!(
        !replay.terminal(),
        "a replay reports stored status; it must not admit on the caller's behalf",
    );

    svc.admit(accepted_id, BOOT)
        .await
        .expect("a redelivery admits the operation acceptance left behind");

    let op = svc
        .operation(common::caller(), accepted_id)
        .await
        .expect("read operation")
        .expect("the operation exists");
    assert_eq!(op.status, OperationStatus::Completed);
    assert_eq!(op.items[0].resource_version, Some(1));

    let entity = svc
        .entity(
            common::caller(),
            &EntityKey::parse(CF_TYPE),
            FieldSelection::full(),
        )
        .await
        .expect("read")
        .expect("admission registered the entity");
    assert_eq!(entity.origin.map(|o| o.resource_version), Some(1));

    drop(svc);
    drop(db);
}

#[tokio::test]
async fn an_entity_without_its_current_state_is_reported_as_corrupt() {
    let db = test_db().await;
    let svc = service(&db);
    submit_admitted(
        &svc,
        &submission("corrupt-schema", CF_TYPE, schema(CF_TYPE)),
        BOOT,
    )
    .await
    .expect("schema accepted");
    submit_admitted(
        &svc,
        &submission(
            "corrupt-instance",
            CF_INSTANCE,
            json!({ "name": "first", "size": 7 }),
        ),
        BOOT,
    )
    .await
    .expect("instance accepted");

    let state = read_durable_state(&db).await;
    let schema_id = state
        .entities
        .iter()
        .find(|row| row.gts_id == CF_TYPE)
        .expect("schema entity")
        .id;
    let instance_id = state
        .entities
        .iter()
        .find(|row| row.gts_id == CF_INSTANCE)
        .expect("instance entity")
        .id;

    {
        let provider: DBProvider<DbError> = DBProvider::new(db.db());
        let conn = provider.conn().expect("conn");
        let scope = allow_all();
        type_schema::Entity::delete_many()
            .filter(type_schema::Column::EntityId.eq(schema_id))
            .secure()
            .scope_with(&scope)
            .exec(&conn)
            .await
            .expect("remove current schema state");
        instance::Entity::delete_many()
            .filter(instance::Column::EntityId.eq(instance_id))
            .secure()
            .scope_with(&scope)
            .exec(&conn)
            .await
            .expect("remove current instance state");
    }

    // Selection must not change the answer: a document-free read still reads the
    // current-state pointer and reports its absence.
    for selection in [FieldSelection::default(), FieldSelection::full()] {
        for (gts_id, expected) in [
            (CF_TYPE, "no current Type Schema state"),
            (CF_INSTANCE, "no current Instance state"),
        ] {
            match svc
                .entity(common::caller(), &EntityKey::parse(gts_id), selection)
                .await
            {
                Err(ServiceError::CorruptDocument(detail)) => {
                    assert!(detail.contains(expected), "unexpected detail: {detail}");
                }
                other => panic!("expected corrupt current state, got {other:?}"),
            }
        }
    }
}

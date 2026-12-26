//! Registered Instances end to end through the admission worker (T10).
//!
//! Every test calls the worker directly, as `admission_worker_test.rs` does: no
//! `sleep`, no timer, no polling (SPEC §13).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use gts::{X_GTS_INSTANCE_REF, X_GTS_TYPE_REF};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;
use toolkit_db::secure::SecureEntityExt;
use toolkit_db::{DbError, DbTx, legacy::DBProvider};
use toolkit_gts::gts_id;
use uuid::Uuid;

use types_registry::config::TypesRegistryConfig;
use types_registry::domain::admission::AdmissionFailureReason;
use types_registry::domain::admission::acceptance::{AcceptanceContext, AcceptanceError, accept};
use types_registry::domain::admission::worker::{Tuning, WorkerError, run_operation};
use types_registry::domain::admission::{Candidate, OperationDispatch, SubmitRequest};
use types_registry::domain::enums as domain_enums;
use types_registry::domain::policy::RegistrationPolicy;
use types_registry::infra::storage::entity::enums as storage_enums;
use types_registry::infra::storage::entity::{instance, instance_revision, version_family};
use types_registry::infra::storage::repo::EntityRepo;

use crate::common;
use common::{allow_all, stores, test_db};

const NOW: OffsetDateTime = datetime!(2026-08-18 09:15:30 UTC);
const LATER: OffsetDateTime = datetime!(2026-08-18 10:20:40 UTC);

/// Conforming type with a dedicated family key to avoid cross-process lock contention.
const TYPE_ID: &str = gts_id!("cf.core.inst.thing.v1~");
/// An Instance of it: a full five-token last segment with no `~`.
const INSTANCE_ID: &str = gts_id!("cf.core.inst.thing.v1~cf.core.inst.first.v1");

struct NoDispatch;

#[async_trait::async_trait]
impl OperationDispatch for NoDispatch {
    async fn enqueue(
        &self,
        _tx: &DbTx<'_>,
        _operation_id: Uuid,
    ) -> Result<toolkit_db::outbox::Wake, types_registry::domain::admission::OutboxError> {
        Ok(toolkit_db::outbox::Wake::empty())
    }
}

fn conforming_schema() -> Value {
    json!({
        "$id": format!("gts://{TYPE_ID}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": { "name": { "type": "string" } },
        "required": ["name"],
    })
}

async fn submit(db: &Arc<DBProvider<DbError>>, key: &str, gts_id: &str, content: Value) -> Uuid {
    let provider: DBProvider<AcceptanceError> = DBProvider::new(db.db());
    let policy = RegistrationPolicy::default();
    let config = TypesRegistryConfig::default();
    let dispatch: Arc<dyn OperationDispatch> = Arc::new(NoDispatch);
    accept(
        &stores(),
        &provider,
        &allow_all(),
        &AcceptanceContext {
            policy: &policy,
            config: &config,
            metrics: &common::metrics(),
        },
        &dispatch,
        &SubmitRequest {
            idempotency_key: Some(key.to_owned()),
            dry_run: false,
            candidates: vec![Candidate {
                gts_id: gts_id.to_owned(),
                content: Some(content),
                expected_resource_version: None,
                force: false,
            }],
        },
        NOW,
    )
    .await
    .expect("accepted")
    .operation_id
}

fn worker(db: &Arc<DBProvider<DbError>>) -> DBProvider<WorkerError> {
    DBProvider::new(db.db())
}

/// Not registered anywhere: entity references match identifiers, never targets.
const REF_TARGET: &str = gts_id!("cf.core.inst.target.v1~");
/// An Instance of [`REF_TARGET`], equally unregistered.
const REF_TARGET_INSTANCE: &str = gts_id!("cf.core.inst.target.v1~cf.core.inst.someone.v1");

#[tokio::test]
async fn entity_refs_check_instance_values_without_requiring_registered_targets() {
    // Each keyword admits its own identifier kind under the operand and refuses the other kind.
    let cases = [
        (
            X_GTS_TYPE_REF,
            [
                ("invalid-ref", "not-a-gts-id", true),
                ("wrong-ref", TYPE_ID, true),
                ("wrong-kind", REF_TARGET_INSTANCE, true),
                ("matching-ref", REF_TARGET, false),
            ],
        ),
        (
            X_GTS_INSTANCE_REF,
            [
                ("invalid-ref", "not-a-gts-id", true),
                ("wrong-ref", INSTANCE_ID, true),
                ("wrong-kind", REF_TARGET, true),
                ("matching-ref", REF_TARGET_INSTANCE, false),
            ],
        ),
    ];
    let tuning = Tuning {
        limits: &common::limits(),
        worker: &common::worker_settings(),
        metrics: &common::metrics(),
        allow_compatibility_force: false,
    };
    for (keyword, values) in cases {
        let db = test_db().await;
        let mut schema = conforming_schema();
        schema["properties"]["name"][keyword] = json!(REF_TARGET);
        let op = submit(&db, "ref-type", TYPE_ID, schema).await;
        let outcome = run_operation(&stores(), &worker(&db), &allow_all(), tuning, op, LATER)
            .await
            .expect("the worker itself must not fail");
        assert_eq!(
            outcome.items[0].status,
            domain_enums::OperationItemStatus::Succeeded,
            "{keyword} must not require the target to be registered: {:?}",
            outcome.items[0].failure,
        );

        for (key, value, expected_failure) in values {
            let op = submit(&db, key, INSTANCE_ID, json!({ "name": value })).await;
            let outcome = run_operation(&stores(), &worker(&db), &allow_all(), tuning, op, LATER)
                .await
                .expect("the worker itself must not fail");
            let item = &outcome.items[0];
            if expected_failure {
                assert_eq!(
                    item.status,
                    domain_enums::OperationItemStatus::Failed,
                    "{keyword} must refuse {value}",
                );
                assert_eq!(
                    item.failure.as_ref().expect("failure").reason,
                    AdmissionFailureReason::InvalidValue,
                    "{keyword} refusing {value}",
                );
            } else {
                assert_eq!(
                    item.status,
                    domain_enums::OperationItemStatus::Succeeded,
                    "a matching identifier needs no registered target under {keyword}: {:?}",
                    item.failure,
                );
            }
        }
    }
}

/// Admit the conforming type, then run one operation and return its outcome.
async fn admit_type_then(
    db: &Arc<DBProvider<DbError>>,
    key: &str,
    gts_id: &str,
    content: Value,
) -> Result<types_registry::domain::admission::worker::OperationOutcome, WorkerError> {
    let type_op = submit(db, "type-key", TYPE_ID, conforming_schema()).await;
    run_operation(
        &stores(),
        &worker(db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        type_op,
        LATER,
    )
    .await
    .expect("the conforming type admits");

    let op = submit(db, key, gts_id, content).await;
    run_operation(
        &stores(),
        &worker(db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        op,
        LATER,
    )
    .await
}

/// An Instance records the exact schema revision that validated it; its current row
/// is a pointer and nothing else.
#[tokio::test]
async fn an_instance_records_the_schema_revision_that_validated_it() {
    let db = test_db().await;
    let outcome = admit_type_then(&db, "k1", INSTANCE_ID, json!({ "name": "first" }))
        .await
        .expect("the worker itself must not fail");

    let item = &outcome.items[0];
    assert_eq!(
        item.status,
        domain_enums::OperationItemStatus::Succeeded,
        "{:?}",
        item.failure,
    );

    let provider = worker(&db);
    let conn = provider.conn().expect("conn");
    let scope = allow_all();

    let type_row = EntityRepo::find_by_gts_id(&conn, &scope, TYPE_ID)
        .await
        .expect("read")
        .expect("the type committed");
    let instance_row = EntityRepo::find_by_gts_id(&conn, &scope, INSTANCE_ID)
        .await
        .expect("read")
        .expect("the instance committed");

    // The entity kind is derived from the identifier, never passed in.
    assert_eq!(instance_row.entity_kind, domain_enums::EntityKind::Instance);
    assert_eq!(type_row.entity_kind, domain_enums::EntityKind::TypeSchema);

    let revisions = instance_revision::Entity::find()
        .filter(instance_revision::Column::EntityId.eq(instance_row.id))
        .secure()
        .scope_with(&scope)
        .all(&conn)
        .await
        .expect("revisions");
    assert_eq!(revisions.len(), 1);
    let revision = &revisions[0];
    assert_eq!(revision.revision_no, 1);
    assert_eq!(
        revision.type_schema_entity_id, type_row.id,
        "the recorded schema entity must be the conforming type",
    );
    assert_eq!(
        revision.type_schema_revision_no, 1,
        "the conforming type's current revision at validation time",
    );
    assert_eq!(
        revision.canonical_value, r#"{"name":"first"}"#,
        "the canonical authored value must be stored exactly",
    );

    // A pointer and nothing more: no artifact, no fingerprint.
    let current = instance::Entity::find()
        .filter(instance::Column::EntityId.eq(instance_row.id))
        .secure()
        .scope_with(&scope)
        .one(&conn)
        .await
        .expect("current")
        .expect("the current pointer");
    assert_eq!(current.revision_no, 1);
}

/// A value violating its schema is a content failure on the item, not a worker
/// fault: retrying would give the same answer forever.
#[tokio::test]
async fn a_value_violating_its_schema_is_refused_on_its_merits() {
    let db = test_db().await;
    // `name` is required by the conforming type, and this value omits it.
    let outcome = admit_type_then(&db, "k1", INSTANCE_ID, json!({ "nickname": "wrong" }))
        .await
        .expect("the worker itself must not fail");

    let item = &outcome.items[0];
    assert_eq!(
        item.status,
        domain_enums::OperationItemStatus::Failed,
        "a value that does not satisfy its type must not commit",
    );
    assert_eq!(
        item.failure.as_ref().map(|f| f.reason.clone()),
        Some(AdmissionFailureReason::InvalidValue),
        "distinct from `invalid_schema`: the schema is fine, the value is not",
    );

    let provider = worker(&db);
    let conn = provider.conn().expect("conn");
    assert!(
        EntityRepo::find_by_gts_id(&conn, &allow_all(), INSTANCE_ID)
            .await
            .expect("read")
            .is_none(),
        "nothing is committed for a refused value",
    );
}

#[tokio::test]
async fn an_instance_without_its_type_fails_with_dependency_diagnostics() {
    let db = test_db().await;
    let op = submit(&db, "k1", INSTANCE_ID, json!({ "name": "orphan" })).await;
    run_operation(
        &stores(),
        &worker(&db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        op,
        LATER,
    )
    .await
    .expect("candidate refusal is a completed admission");
    let conn = db.conn().expect("connection");
    let items =
        types_registry::infra::storage::repo::OperationRepo::find_items(&conn, &allow_all(), op)
            .await
            .expect("read items");
    let error: serde_json::Value =
        serde_json::from_str(items[0].error_payload.as_deref().expect("refusal payload"))
            .expect("JSON");
    assert_eq!(error["reason"], "dependency_not_found");
    assert_eq!(error["dependency_id"], TYPE_ID);
    assert_eq!(error["dependency_kind"], "conforming_type");
}

/// **A family holds one kind.** `family_key` drops the trailing `~`, so `…thing.v1~`
/// and `…thing.v1` share a key. Refused as `family_kind_conflict`, not
/// `already_exists`: the identifier is free.
#[tokio::test]
async fn an_instance_may_not_join_a_type_schema_family() {
    let db = test_db().await;

    // A Type Schema and an Instance that share a `family_key`: the schema is
    // `…thing.v1~` and the instance is the same identifier without the terminator.
    let schema_id = gts_id!("cf.core.inst.thing.v1~cf.core.inst.first.v1~");
    let instance_id = gts_id!("cf.core.inst.thing.v1~cf.core.inst.first.v1");

    let type_op = submit(&db, "type-key", TYPE_ID, conforming_schema()).await;
    run_operation(
        &stores(),
        &worker(&db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        type_op,
        LATER,
    )
    .await
    .expect("the base type admits");

    let derived = json!({
        "$id": format!("gts://{schema_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "allOf": [{ "$ref": format!("gts://{TYPE_ID}") }],
    });
    let schema_op = submit(&db, "k-schema", schema_id, derived).await;
    let schema_outcome = run_operation(
        &stores(),
        &worker(&db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        schema_op,
        LATER,
    )
    .await
    .expect("the worker itself must not fail");
    assert_eq!(
        schema_outcome.items[0].status,
        domain_enums::OperationItemStatus::Succeeded,
        "the derived Type Schema founds the family: {:?}",
        schema_outcome.items[0].failure,
    );

    // Same family key, other kind.
    let instance_op = submit(&db, "k-instance", instance_id, json!({ "name": "clash" })).await;
    let outcome = run_operation(
        &stores(),
        &worker(&db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        instance_op,
        LATER,
    )
    .await
    .expect("the worker itself must not fail");

    let item = &outcome.items[0];
    assert_eq!(item.status, domain_enums::OperationItemStatus::Failed);
    assert_eq!(
        item.failure.as_ref().map(|f| f.reason.clone()),
        Some(AdmissionFailureReason::FamilyKindConflict),
        "not `already_exists`: the identifier is free, the family is the conflict",
    );

    // Exactly one family row, and it still holds only the schema.
    let provider = worker(&db);
    let conn = provider.conn().expect("conn");
    let families = version_family::Entity::find()
        .secure()
        .scope_with(&allow_all())
        .all(&conn)
        .await
        .expect("families");
    let shared = families
        .iter()
        .filter(|f| f.family_key.ends_with("inst.first"))
        .count();
    assert_eq!(shared, 1, "one family key, not two: {families:?}");
}

/// The reverse order, asserted separately: a rule that holds only in the order it
/// was written is not the rule.
#[tokio::test]
async fn a_type_schema_may_not_join_an_instance_family() {
    let db = test_db().await;
    let instance_id = gts_id!("cf.core.inst.thing.v1~cf.core.inst.first.v1");
    let schema_id = gts_id!("cf.core.inst.thing.v1~cf.core.inst.first.v1~");

    let outcome = admit_type_then(&db, "k-instance", instance_id, json!({ "name": "first" }))
        .await
        .expect("the worker itself must not fail");
    assert_eq!(
        outcome.items[0].status,
        domain_enums::OperationItemStatus::Succeeded,
        "the Instance founds the family: {:?}",
        outcome.items[0].failure,
    );

    let derived = json!({
        "$id": format!("gts://{schema_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "allOf": [{ "$ref": format!("gts://{TYPE_ID}") }],
    });
    let schema_op = submit(&db, "k-schema", schema_id, derived).await;
    let schema_outcome = run_operation(
        &stores(),
        &worker(&db),
        &allow_all(),
        Tuning {
            limits: &common::limits(),
            worker: &common::worker_settings(),
            metrics: &common::metrics(),
            allow_compatibility_force: false,
        },
        schema_op,
        LATER,
    )
    .await
    .expect("the worker itself must not fail");

    let item = &schema_outcome.items[0];
    assert_eq!(item.status, domain_enums::OperationItemStatus::Failed);
    assert_eq!(
        item.failure.as_ref().map(|f| f.reason.clone()),
        Some(AdmissionFailureReason::FamilyKindConflict),
    );
}

#[tokio::test]
async fn an_instance_admits_against_a_type_from_an_earlier_operation() {
    let db = test_db().await;
    let outcome = admit_type_then(&db, "k1", INSTANCE_ID, json!({ "name": "later" }))
        .await
        .expect("the worker itself must not fail");
    assert_eq!(
        outcome.items[0].status,
        domain_enums::OperationItemStatus::Succeeded,
        "{:?}",
        outcome.items[0].failure,
    );

    let provider = worker(&db);
    let conn = provider.conn().expect("conn");
    let edges = types_registry::infra::storage::entity::dependency::Entity::find()
        .secure()
        .scope_with(&allow_all())
        .all(&conn)
        .await
        .expect("edges");
    let instance_row = EntityRepo::find_by_gts_id(&conn, &allow_all(), INSTANCE_ID)
        .await
        .expect("read")
        .expect("committed");
    let type_row = EntityRepo::find_by_gts_id(&conn, &allow_all(), TYPE_ID)
        .await
        .expect("read")
        .expect("committed");
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert_eq!(edges[0].from_entity_id, instance_row.id);
    assert_eq!(edges[0].to_entity_id, type_row.id);
    assert_eq!(
        edges[0].kind,
        types_registry::infra::storage::entity::enums::DependencyKind::InstanceOf,
    );

    // And the storage vocabulary agrees with the domain's on the kind.
    let row = EntityRepo::find_by_gts_id(&conn, &allow_all(), INSTANCE_ID)
        .await
        .expect("read")
        .expect("committed");
    let raw = types_registry::infra::storage::entity::entity::Entity::find()
        .filter(types_registry::infra::storage::entity::entity::Column::Id.eq(row.id))
        .secure()
        .scope_with(&allow_all())
        .one(&conn)
        .await
        .expect("raw")
        .expect("row");
    assert_eq!(raw.entity_kind, storage_enums::EntityKind::Instance);
}

use serde_json::json;
use task_engine_sdk::gts::{DEAD_LETTER_QUEUE, DEFAULT_QUEUE, ENTRY_NOTE, SYSTEM_QUEUE};
use task_engine_sdk::{QueueKind, QueueOrder};
use types_registry_sdk::testing_platform::{MockTypesRegistry, Seed};
use uuid::Uuid;

use super::*;
use crate::infra::gts::publication_entities;

const EXPORT_TYPE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~";

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(Uuid::new_v4())
        .build()
        .expect("a valid context")
}

/// A registry that holds what the engine publishes.
fn registry() -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    for (id, document) in publication_entities().expect("the documents are valid") {
        registry.seed(id.as_ref(), document);
    }
    registry
}

fn catalog(registry: &Arc<MockTypesRegistry>) -> RegistryCatalog {
    RegistryCatalog::new(registry.clone(), TrustLimitsConfig::default())
}

fn export_type(traits: &Value) -> Value {
    json!({
        "$id": format!("gts://{EXPORT_TYPE}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "allOf": [
            {"$ref": "gts://gts.cf.core.tasks.task.v1~"},
            {"type": "object", "properties": {"input": {
                "type": "object",
                "properties": {"report_id": {"type": "string"}},
                "required": ["report_id"]
            }}}
        ],
        "x-gts-traits": traits
    })
}

#[tokio::test]
async fn the_built_in_queues_resolve() {
    let registry = registry();
    let catalog = catalog(&registry);
    let default = catalog
        .queue(&ctx(), DEFAULT_QUEUE)
        .await
        .expect("the default queue");
    assert_eq!(default.id, DEFAULT_QUEUE);
    assert_eq!(default.kind, QueueKind::Standard);
    assert_eq!(default.order, QueueOrder::RoundRobin);
    assert_eq!(default.timeouts.heartbeat_secs, Some(30));
    assert_eq!(default.retry.as_ref().map(|r| r.max_retries), Some(3));
    assert!(!default.uuid.is_nil());

    let system = catalog
        .queue(&ctx(), SYSTEM_QUEUE)
        .await
        .expect("the system queue");
    assert_ne!(system.uuid, default.uuid);
    let dead = catalog
        .queue(&ctx(), DEAD_LETTER_QUEUE)
        .await
        .expect("the dead-letter queue");
    assert_eq!(dead.kind, QueueKind::DeadLetter);
}

#[tokio::test]
async fn a_registered_task_type_resolves_with_its_traits() {
    let registry = registry();
    registry.seed(
        EXPORT_TYPE,
        export_type(&json!({
            "default_queue": SYSTEM_QUEUE,
            "timeouts": {"execution_timeout_secs": 900},
            "retry_policy": {"max_retries": 2, "strategy": "fixed", "base_interval_secs": 5, "max_interval_secs": 5}
        })),
    );
    let ty = catalog(&registry)
        .task_type(&ctx(), EXPORT_TYPE)
        .await
        .expect("the type");
    assert_eq!(ty.id, EXPORT_TYPE);
    assert!(!ty.tenant_owned);
    assert_eq!(ty.timeouts.execution_secs, Some(900));
    assert_eq!(ty.retry.as_ref().map(|r| r.max_retries), Some(2));
    assert_eq!(ty.default_queue.as_deref(), Some(SYSTEM_QUEUE));
    assert!(!ty.revision.is_empty());
    assert!(ty.schema.is_object());
}

#[tokio::test]
async fn what_was_removed_from_the_registry_resolves_and_says_so() {
    const QUEUE: &str = "gts.cf.core.tasks.queue.v1~acme.app.jobs.main.v1";
    let registry = registry();
    let catalog = catalog(&registry);
    let queue = json!({"id": QUEUE});
    registry.seed(EXPORT_TYPE, export_type(&json!({})));
    registry.seed(QUEUE, queue.clone());
    let ty = catalog.task_type(&ctx(), EXPORT_TYPE).await.expect("type");
    let before = catalog.queue(&ctx(), QUEUE).await.expect("queue");
    assert_eq!(
        (ty.standing, before.standing),
        (Standing::Active, Standing::Active)
    );

    // The registry keeps a removed entity and answers a read of it.
    registry.seed_entity(Seed::new(EXPORT_TYPE, export_type(&json!({}))).deleted());
    registry.seed_entity(Seed::new(QUEUE, queue).deleted());
    let gone = catalog.task_type(&ctx(), EXPORT_TYPE).await.expect("type");
    assert_eq!(gone.standing, Standing::Removed);
    assert_eq!((gone.uuid, &gone.schema), (ty.uuid, &ty.schema));
    let gone = catalog.queue(&ctx(), QUEUE).await.expect("queue");
    assert_eq!(gone.standing, Standing::Removed);
    assert_eq!(gone.uuid, before.uuid);
    // The names of what the tasks refer to are still there.
    assert_eq!(
        catalog.task_type_name(&ctx(), ty.uuid).await.as_deref(),
        Ok(EXPORT_TYPE)
    );
    assert_eq!(
        catalog.queue_name(&ctx(), before.uuid).await.as_deref(),
        Ok(QUEUE)
    );
}

#[tokio::test]
async fn a_type_outside_the_limits_is_refused_with_the_setting() {
    let registry = registry();
    registry.seed(
        EXPORT_TYPE,
        export_type(&json!({"timeouts": {"execution_timeout_secs": 999_999}})),
    );
    let error = catalog(&registry)
        .task_type(&ctx(), EXPORT_TYPE)
        .await
        .expect_err("refused");
    match error {
        CatalogError::Refused { kind, id, error } => {
            assert_eq!(kind, CatalogKind::TaskType);
            assert_eq!(id, EXPORT_TYPE);
            assert_eq!(error.setting, "timeouts.execution_timeout_secs");
        }
        other => panic!("unexpected: {other}"),
    }
}

#[tokio::test]
async fn what_is_not_there_or_of_another_kind_is_unknown() {
    let registry = registry();
    let catalog = catalog(&registry);
    let unknown =
        |result: Result<(), CatalogError>| matches!(result, Err(CatalogError::Unknown { .. }));

    // Not registered.
    assert!(unknown(
        catalog.task_type(&ctx(), EXPORT_TYPE).await.map(drop)
    ));
    assert!(unknown(
        catalog
            .queue(&ctx(), "gts.cf.core.tasks.queue.v1~acme.app.jobs.main.v1")
            .await
            .map(drop)
    ));
    // The abstract base type is not a task type a task can have.
    assert!(unknown(
        catalog
            .task_type(&ctx(), "gts.cf.core.tasks.task.v1~")
            .await
            .map(drop)
    ));
    // An identifier of another kind is not looked up at all.
    assert!(unknown(
        catalog.task_type(&ctx(), DEFAULT_QUEUE).await.map(drop)
    ));
    assert!(unknown(
        catalog.task_type(&ctx(), ENTRY_NOTE).await.map(drop)
    ));
    assert!(unknown(catalog.queue(&ctx(), EXPORT_TYPE).await.map(drop)));
    assert!(unknown(
        catalog.entry_type(&ctx(), EXPORT_TYPE).await.map(drop)
    ));
    assert!(unknown(
        catalog.task_type(&ctx(), "not a gts id").await.map(drop)
    ));
    assert!(unknown(catalog.queue(&ctx(), "").await.map(drop)));
}

#[tokio::test]
async fn the_built_in_entry_types_resolve() {
    let registry = registry();
    let note = catalog(&registry)
        .entry_type(&ctx(), ENTRY_NOTE)
        .await
        .expect("the note type");
    assert_eq!(note.id, ENTRY_NOTE);
    assert!(note.schema.is_object());
}

//! A person's schema changed while the gear runs, through the gear's own wiring: the next message is planned,
//! written and read over the schema as it is then.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use authz_resolver_sdk::PolicyEnforcer;
use serde_json::json;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::pipeline::{Pipeline, assemble_with};
use super::storage::subject_schema_repo::SeaOrmSubjectSchemaRepository;
use crate::config::{CategoryCheckConfig, ConstructConfig};
use crate::domain::error::DomainError;
use crate::domain::model_client::{
    ModelClient, ModelError, ModelOutput, ModelRequest, ModelResponse, ToolCall, ToolSpec,
};
use crate::domain::profile_schema::SchemaChange;
use crate::domain::review_queue::{ReviewOutcome, ReviewStatus};
use crate::domain::schema_service::{SchemaService, StoredSchemas};
use crate::domain::subject_settings::SubjectKey;
use crate::test_support::{
    AllowResolver, IntakeFixture, MemoryReviews, NoTenantResolver, Scripted, answer, chat_record,
    context_of, deletion_tables, fake_graph_storage, inmem_db, settings_service,
    unchecked_processing,
};

fn adds(kind: &str, value: &serde_json::Value) -> ModelResponse {
    answer(ModelOutput::ToolCalls(vec![tool(
        "call_0",
        "add",
        json!({ "kind": kind, "value": value, "confidence": 0.9 }),
    )]))
}

fn complete() -> ModelResponse {
    answer(ModelOutput::Text("The plan is complete.".to_owned()))
}

fn model(answers: Vec<ModelResponse>) -> Arc<Scripted> {
    Arc::new(Scripted(std::sync::Mutex::new(answers.into())))
}

type Schemas = SchemaService<SeaOrmSubjectSchemaRepository>;

struct Gear {
    db: toolkit_db::Db,
    pipeline: Pipeline,
    schemas: Schemas,
    reviews: Arc<MemoryReviews>,
    schema_events: Arc<crate::test_support::RecordingSchemaEvents>,
    intake: crate::api::rest::types::ConcreteIntake,
    cancel: CancellationToken,
    running: tokio::task::JoinHandle<()>,
}

async fn gear(model: Arc<impl ModelClient + 'static>) -> Gear {
    let db = inmem_db().await;
    let cfg = ConstructConfig {
        processing_identity: Some(Uuid::new_v4()),
        // One worker, so the messages of a test are processed in the order they are sent.
        processing: crate::config::ProcessingConfig {
            workers: std::num::NonZeroUsize::MIN,
            ..unchecked_processing()
        },
        profile_category_check: Some(CategoryCheckConfig::OneCall),
        ..ConstructConfig::default()
    }
    .validated()
    .unwrap();
    let repo = Arc::new(SeaOrmSubjectSchemaRepository::new());
    let provider = Arc::new(toolkit_db::legacy::DBProvider::new(db.clone()));
    let reviews = Arc::new(MemoryReviews::default());
    let mut pipeline = assemble_with(
        &cfg,
        Some(model),
        fake_graph_storage(),
        Arc::new(settings_service(&db, Arc::new(AllowResolver), true)),
        Arc::clone(&reviews) as _,
        deletion_tables(&db),
        PolicyEnforcer::new(Arc::new(AllowResolver)),
        Arc::new(NoTenantResolver),
        Arc::new(StoredSchemas::new(Arc::clone(&provider), Arc::clone(&repo))),
    )
    .expect("the pipeline assembles");
    let schema_events = Arc::new(crate::test_support::RecordingSchemaEvents::default());
    let schemas = SchemaService::new(
        provider,
        repo,
        Arc::clone(&pipeline.schema_effects),
        Arc::clone(&schema_events) as _,
        PolicyEnforcer::new(Arc::new(AllowResolver)),
    );
    let worker = pipeline.worker.take().expect("processing is wired");
    let intake = IntakeFixture {
        hand_off_to: Some(Arc::clone(&pipeline.hand_off)),
        ..IntakeFixture::default()
    }
    .build(&db);
    let cancel = CancellationToken::new();
    let running = tokio::spawn(worker.run(cancel.clone()));
    Gear {
        db,
        pipeline,
        schemas,
        reviews,
        schema_events,
        intake,
        cancel,
        running,
    }
}

impl Gear {
    /// The status of the review request `id`.
    fn request_status(&self, id: Uuid) -> ReviewStatus {
        self.reviews
            .requests
            .lock()
            .unwrap()
            .iter()
            .find(|(request, _)| request.id == id)
            .map(|(request, _)| request.status.clone())
            .expect("the request is held")
    }

    /// How many nodes the schema service has recorded as forgotten.
    fn forgotten_nodes(&self) -> usize {
        self.schema_events
            .forgotten
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.nodes)
            .sum()
    }

    async fn send(&self, tenant: Uuid, subject: Uuid, provenance: &str) {
        self.intake
            .submit(
                &context_of(Uuid::new_v4(), Uuid::new_v4()),
                tenant,
                chat_record(subject, provenance, "v1"),
            )
            .await
            .expect("intake answers");
    }

    /// The nodes the profile read serves, each with the name of its kind.
    async fn all(
        &self,
        tenant: Uuid,
        subject: Uuid,
    ) -> Vec<(String, crate::domain::profile_read::StoredFact)> {
        let reader = context_of(Uuid::new_v4(), tenant);
        let view = self
            .pipeline
            .profile
            .read(&reader, None, subject)
            .await
            .unwrap();
        view.categories
            .into_iter()
            .flat_map(|group| {
                let name = group.category.name().to_owned();
                group
                    .facts
                    .into_iter()
                    .map(move |fact| (name.clone(), fact))
            })
            .collect()
    }

    /// The kinds with nodes the profile read serves, each with the value of a node.
    async fn kinds(&self, tenant: Uuid, subject: Uuid) -> Vec<(String, serde_json::Value)> {
        let all = self.all(tenant, subject).await;
        all.into_iter()
            .map(|(kind, fact)| (kind, fact.value))
            .collect()
    }

    /// The nodes of `kind` the profile read serves.
    async fn nodes(
        &self,
        tenant: Uuid,
        subject: Uuid,
        kind: &str,
    ) -> Vec<crate::domain::profile_read::StoredFact> {
        let all = self.all(tenant, subject).await;
        all.into_iter()
            .filter(|(name, _)| name == kind)
            .map(|(_, fact)| fact)
            .collect()
    }

    /// Removes the node kind `kind` and the links that name it, as the host does; gives the changes that add them
    /// back.
    async fn remove_kind(
        &self,
        owner: &SecurityContext,
        subject: Uuid,
        kind: &str,
    ) -> Vec<SchemaChange> {
        let doc = self.schemas.schema(owner, subject).await.unwrap().schema;
        let links: Vec<_> = doc
            .links
            .iter()
            .filter(|link| link.from.iter().chain(&link.to).any(|end| end == kind))
            .cloned()
            .collect();
        let node = doc
            .nodes
            .iter()
            .find(|node| node.name == kind)
            .unwrap()
            .clone();
        let mut removal: Vec<SchemaChange> = links
            .iter()
            .map(|link| SchemaChange::RemoveLinkKind {
                name: link.name.clone(),
            })
            .collect();
        removal.push(SchemaChange::RemoveNodeKind {
            name: kind.to_owned(),
        });
        self.schemas
            .change(owner, subject, &removal)
            .await
            .expect("the host removes the kind");
        let mut restore = vec![SchemaChange::AddNodeKind { kind: node }];
        restore.extend(
            links
                .into_iter()
                .map(|kind| SchemaChange::AddLinkKind { kind }),
        );
        restore
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.running.await.unwrap();
    }
}

async fn until<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(found) = probe().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

use crate::test_support::add_pets as pets;

#[tokio::test]
async fn a_kind_added_without_a_restart_takes_a_node_from_the_next_message() {
    let rex = json!({ "name": "Rex", "species": "dog" });
    let model = model(vec![adds("pets", &rex), complete()]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());

    gear.schemas
        .change(&context_of(subject, tenant), subject, &[pets()])
        .await
        .expect("the host adds the kind");
    gear.send(tenant, subject, "chat/t/1").await;

    let found = until("the pets node", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;
    assert_eq!(found, [("pets".to_owned(), rex)]);
    gear.stop().await;
}

#[tokio::test]
async fn a_kind_the_schema_does_not_have_takes_no_node() {
    let model = model(vec![
        adds("pets", &json!({ "name": "Rex" })),
        complete(),
        adds("person", &json!({ "name": "Ann" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());

    // The first message names a kind the schema lacks and is refused; the second names a person. With one worker the
    // second is stored only after the first has been processed in full.
    gear.send(tenant, subject, "chat/t/1").await;
    gear.send(tenant, subject, "chat/t/2").await;
    let kinds = until("the person", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;

    assert_eq!(kinds, [("person".to_owned(), json!({ "name": "Ann" }))]);
    // Nothing was written to graph storage either: a node of "pets" that was merely hidden from the read would
    // show once the schema has the kind.
    gear.schemas
        .change(&context_of(subject, tenant), subject, &[pets()])
        .await
        .unwrap();
    assert_eq!(
        gear.kinds(tenant, subject).await,
        [("person".to_owned(), json!({ "name": "Ann" }))]
    );
    gear.stop().await;
}

#[tokio::test]
async fn a_kind_removed_without_a_restart_forgets_its_nodes_and_takes_no_more() {
    let model = model(vec![
        adds("project", &json!({ "name": "Rust" })),
        complete(),
        adds("project", &json!({ "name": "Go" })),
        complete(),
        adds("person", &json!({ "name": "Ann" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);

    gear.send(tenant, subject, "chat/t/1").await;
    until("the project", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;

    gear.schemas
        .change(
            &owner,
            subject,
            &[SchemaChange::RemoveNodeKind {
                name: "project".to_owned(),
            }],
        )
        .await
        .expect("the host removes the kind");
    assert!(
        gear.kinds(tenant, subject).await.is_empty(),
        "its nodes are gone"
    );

    // The second message names a project and is refused; the third is a person, which the schema still has. Once
    // the person is stored, the second has been processed in full, and left no project.
    gear.send(tenant, subject, "chat/t/2").await;
    gear.send(tenant, subject, "chat/t/3").await;
    let kinds = until("the person", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;
    assert_eq!(kinds, [("person".to_owned(), json!({ "name": "Ann" }))]);
    let view = gear.schemas.schema(&owner, subject).await.unwrap();
    assert!(view.schema.nodes.iter().all(|kind| kind.name != "project"));
    gear.stop().await;
}

#[tokio::test]
async fn the_nodes_of_a_removed_kind_are_forgotten_in_graph_storage_not_only_hidden() {
    let model = model(vec![
        adds("project", &json!({ "name": "Rust" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);
    gear.send(tenant, subject, "chat/t/1").await;
    until("the project", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;
    let remove = |name: &str| SchemaChange::RemoveNodeKind {
        name: name.to_owned(),
    };
    let doc = gear.schemas.schema(&owner, subject).await.unwrap().schema;
    let project = doc
        .nodes
        .iter()
        .find(|kind| kind.name == "project")
        .unwrap()
        .clone();
    gear.schemas
        .change(&owner, subject, &[remove("project")])
        .await
        .unwrap();

    // Added again, the kind is empty: a node merely hidden would come back with it.
    gear.schemas
        .change(
            &owner,
            subject,
            &[SchemaChange::AddNodeKind { kind: project }],
        )
        .await
        .expect("the same kind is added again");

    assert!(gear.kinds(tenant, subject).await.is_empty());
    gear.stop().await;
}

/// A schema without "project", stored the way a change stores it but without the removal that follows: the state a
/// crash or a failed removal leaves, with the nodes of the kind still in graph storage.
async fn store_without(gear: &Gear, tenant: Uuid, subject: Uuid, kind: &str) {
    use crate::domain::profile_schema::{SchemaChange, SubjectSchemaRepository, apply};
    let owner = context_of(subject, tenant);
    let before = gear.schemas.schema(&owner, subject).await.unwrap();
    let next = apply(
        &before.schema,
        &[SchemaChange::RemoveNodeKind {
            name: kind.to_owned(),
        }],
    )
    .unwrap();
    let expected = (before.version > 0).then_some(before.version);
    let conn = gear.db.conn().expect("connection");
    let stored = SeaOrmSubjectSchemaRepository::new()
        .store(
            &conn,
            &toolkit_security::AccessScope::allow_all(),
            SubjectKey {
                tenant_id: tenant,
                subject_id: subject,
            },
            expected,
            &next,
            0,
        )
        .await
        .unwrap();
    assert!(matches!(
        stored,
        crate::domain::profile_schema::SchemaStore::Stored(_)
    ));
}

#[tokio::test]
async fn nodes_of_a_kind_the_schema_lost_are_hidden_from_every_read_and_swept_by_the_next_change() {
    let model = model(vec![
        adds("project", &json!({ "name": "Rust" })),
        complete(),
        adds("person", &json!({ "name": "Ann" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);
    gear.send(tenant, subject, "chat/t/1").await;
    until("the project", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;

    store_without(&gear, tenant, subject, "project").await;

    // Hidden: neither the profile read nor the subject's own view fails or shows the node.
    assert!(gear.kinds(tenant, subject).await.is_empty());
    let own = gear
        .pipeline
        .subject_control
        .view(&owner, subject, &toolkit_odata::ODataQuery::new())
        .await
        .expect("the subject's view reads a profile with a node of a lost kind");
    assert!(own.page.items.is_empty(), "{own:?}");

    // A message to this person is planned, written and read over a profile that holds the node of the lost kind:
    // the planner's read skips it instead of failing, so the record is processed.
    gear.send(tenant, subject, "chat/t/2").await;
    let kinds = until("the person", async || {
        Some(gear.kinds(tenant, subject).await).filter(|kinds| !kinds.is_empty())
    })
    .await;
    assert_eq!(kinds, [("person".to_owned(), json!({ "name": "Ann" }))]);

    // Swept: a change that changes nothing forgets it, so the kind added again is empty.
    gear.schemas.change(&owner, subject, &[]).await.unwrap();
    let project = crate::domain::profile_schema::SchemaChange::AddNodeKind {
        kind: construct_sdk::schema_doc::SchemaDoc::of(
            &construct_sdk::linked_schema::default_schema(),
        )
        .nodes
        .into_iter()
        .find(|kind| kind.name == "project")
        .unwrap(),
    };
    gear.schemas
        .change(&owner, subject, &[project])
        .await
        .unwrap();
    assert_eq!(
        gear.kinds(tenant, subject).await,
        [("person".to_owned(), json!({ "name": "Ann" }))],
        "the swept node does not come back with its kind"
    );
    gear.stop().await;
}

#[tokio::test]
async fn removing_a_kind_closes_the_review_requests_of_the_nodes_it_forgets() {
    let model = model(vec![
        adds("project", &json!({ "name": "Rust" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);

    gear.send(tenant, subject, "chat/t/1").await;
    let project = until("the project", async || {
        let reader = context_of(subject, tenant);
        let view = gear
            .pipeline
            .profile
            .read(&reader, None, subject)
            .await
            .unwrap();
        view.categories
            .into_iter()
            .find(|group| group.category.name() == "project")
            .and_then(|group| group.facts.into_iter().next())
    })
    .await;

    // The person flags the project, then removes the project kind from their schema.
    let flagged = gear
        .pipeline
        .review_queue
        .flag(&owner, subject, &project.node_key, None)
        .await
        .expect("the person flags the project");
    gear.schemas
        .change(
            &owner,
            subject,
            &[SchemaChange::RemoveNodeKind {
                name: "project".to_owned(),
            }],
        )
        .await
        .expect("the person removes the kind");

    // The node is forgotten: its request is closed as deleted, and reviewers no longer see the flagged value.
    let status = gear.request_status(flagged.id);
    assert!(
        matches!(&status, ReviewStatus::Closed(closed) if closed.outcome == ReviewOutcome::Deleted),
        "a forgotten node's review request is {status:?}"
    );
    gear.stop().await;
}

fn adds_owned(kind: &str, value: &serde_json::Value, owner: usize) -> ModelResponse {
    answer(ModelOutput::ToolCalls(vec![ToolCall {
        id: "call_0".to_owned(),
        name: "add".to_owned(),
        arguments: json!({ "kind": kind, "value": value, "confidence": 0.9, "owner": owner }),
    }]))
}

#[tokio::test]
async fn removing_a_kind_closes_the_requests_of_the_nodes_it_takes_with_it() {
    // A commitment owned by a project node is of a kind the schema keeps, and goes with its owner.
    let model = model(vec![
        adds("project", &json!({ "name": "Rust" })),
        complete(),
        adds_owned(
            "commitment",
            &json!({ "kind": "action", "text": "Ship it" }),
            1,
        ),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);
    gear.send(tenant, subject, "chat/t/1").await;
    until("the project", async || {
        let view = gear
            .pipeline
            .profile
            .read(&context_of(subject, tenant), None, subject)
            .await
            .unwrap();
        view.categories
            .into_iter()
            .find(|group| group.category.name() == "project")
            .and_then(|group| group.facts.into_iter().next())
    })
    .await;
    gear.send(tenant, subject, "chat/t/2").await;
    let commitment = until("the commitment", async || {
        let view = gear
            .pipeline
            .profile
            .read(&context_of(subject, tenant), None, subject)
            .await
            .unwrap();
        view.categories
            .into_iter()
            .find(|group| group.category.name() == "commitment")
            .and_then(|group| group.facts.into_iter().next())
    })
    .await;
    let flagged = gear
        .pipeline
        .review_queue
        .flag(&owner, subject, &commitment.node_key, None)
        .await
        .expect("the person flags the commitment");

    gear.schemas
        .change(
            &owner,
            subject,
            &[SchemaChange::RemoveNodeKind {
                name: "project".to_owned(),
            }],
        )
        .await
        .expect("the person removes the project kind");

    let status = gear.request_status(flagged.id);
    assert!(
        matches!(&status, ReviewStatus::Closed(closed) if closed.outcome == ReviewOutcome::Deleted),
        "the request on a node that went with its owner is {status:?}"
    );
    gear.stop().await;
}

#[tokio::test]
async fn a_failed_close_keeps_the_nodes_and_the_next_change_closes_and_forgets_them() {
    let model = model(vec![
        adds("project", &json!({ "name": "Rust" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);
    gear.send(tenant, subject, "chat/t/1").await;
    let project = until("the project", async || {
        let reader = context_of(subject, tenant);
        let view = gear
            .pipeline
            .profile
            .read(&reader, None, subject)
            .await
            .unwrap();
        view.categories
            .into_iter()
            .find(|group| group.category.name() == "project")
            .and_then(|group| group.facts.into_iter().next())
    })
    .await;
    let flagged = gear
        .pipeline
        .review_queue
        .flag(&owner, subject, &project.node_key, None)
        .await
        .expect("the person flags the project");

    gear.reviews
        .close_open_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let removal = [SchemaChange::RemoveNodeKind {
        name: "project".to_owned(),
    }];
    let answer = gear.schemas.change(&owner, subject, &removal).await;
    assert!(
        matches!(answer, Err(DomainError::Unavailable(_))),
        "{answer:?}"
    );
    assert!(
        gear.reviews
            .close_open_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0,
        "the close was asked for"
    );
    assert!(
        matches!(gear.request_status(flagged.id), ReviewStatus::Open { .. }),
        "the request stays open while its close fails"
    );
    assert_eq!(
        gear.forgotten_nodes(),
        0,
        "the nodes are kept, and not counted, while the close fails"
    );

    gear.reviews
        .close_open_fails
        .store(false, std::sync::atomic::Ordering::SeqCst);
    gear.schemas
        .change(&owner, subject, &[])
        .await
        .expect("an empty change finishes the removal");
    assert!(matches!(
        gear.request_status(flagged.id),
        ReviewStatus::Closed(_)
    ));
    assert_eq!(
        gear.forgotten_nodes(),
        1,
        "the node and its count are recorded once the removal is finished"
    );
    gear.stop().await;
}

/// A model that answers as a script, keeps the tools its latest call was offered, and can hold its first call until
/// a test lets it go.
struct Offering {
    script: Scripted,
    offered: Mutex<Vec<ToolSpec>>,
    hold: Option<(Arc<Notify>, Arc<Semaphore>)>,
    started: AtomicBool,
}

impl Offering {
    fn new(answers: Vec<ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            script: Scripted(Mutex::new(answers.into())),
            offered: Mutex::default(),
            hold: None,
            started: AtomicBool::new(false),
        })
    }

    /// The first call tells `reached` and waits for a permit of `release`.
    fn held(
        answers: Vec<ModelResponse>,
        reached: &Arc<Notify>,
        release: &Arc<Semaphore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            hold: Some((Arc::clone(reached), Arc::clone(release))),
            ..Arc::into_inner(Self::new(answers)).unwrap()
        })
    }

    /// Whether the `add` tool of the latest call takes nodes of `kind`.
    fn offers(&self, kind: &str) -> bool {
        let offered = self.offered.lock().unwrap();
        let add = offered
            .iter()
            .find(|tool| tool.name == "add")
            .expect("the model was offered the add tool");
        add.parameters["properties"]["kind"]["enum"]
            .as_array()
            .expect("the add tool lists its kinds")
            .iter()
            .any(|name| name == kind)
    }
}

#[async_trait::async_trait]
impl ModelClient for Offering {
    async fn complete(
        &self,
        ctx: &SecurityContext,
        request: &ModelRequest,
    ) -> Result<ModelResponse, ModelError> {
        *self.offered.lock().unwrap() = request.tools.clone();
        if let Some((reached, release)) = &self.hold
            && !self.started.swap(true, Ordering::SeqCst)
        {
            reached.notify_one();
            release.acquire().await.unwrap().forget();
        }
        self.script.complete(ctx, request).await
    }
}

fn plan(calls: Vec<ToolCall>) -> ModelResponse {
    answer(ModelOutput::ToolCalls(calls))
}

fn tool(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

#[tokio::test]
async fn the_kinds_offered_to_the_model_and_the_source_of_a_node_follow_the_schema() {
    let rex = json!({ "name": "Rex", "species": "dog" });
    let model = Offering::new(vec![
        adds("person", &json!({ "name": "Ann" })),
        complete(),
        adds("pets", &rex),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());

    gear.send(tenant, subject, "chat/t/1").await;
    until("the person", async || {
        Some(gear.nodes(tenant, subject, "person").await).filter(|nodes| !nodes.is_empty())
    })
    .await;
    assert!(!model.offers("pets"), "the default schema has no pets");

    gear.schemas
        .change(&context_of(subject, tenant), subject, &[pets()])
        .await
        .expect("the host adds the kind");
    gear.send(tenant, subject, "chat/t/2").await;
    let found = until("the pets node", async || {
        Some(gear.nodes(tenant, subject, "pets").await).filter(|nodes| !nodes.is_empty())
    })
    .await;

    assert!(model.offers("pets"), "the added kind is offered");
    assert_eq!(found[0].value, rex);
    let [learned] = found[0].learned.as_slice() else {
        panic!("one source, got {:?}", found[0]);
    };
    assert_eq!(learned.message.as_deref(), Some("chat/t/2"));
    gear.stop().await;
}

#[tokio::test]
async fn a_kind_removed_is_no_longer_offered_and_its_nodes_are_gone_not_only_hidden() {
    let model = Offering::new(vec![
        plan(vec![
            tool(
                "a1",
                "add",
                json!({ "kind": "person", "value": { "name": "Ann" }, "confidence": 1.0 }),
            ),
            tool(
                "a2",
                "add",
                json!({ "kind": "project", "value": { "name": "Rust" }, "confidence": 1.0 }),
            ),
            tool(
                "a3",
                "link",
                json!({ "kind": "works_on", "from": 1, "to": 2, "confidence": 1.0 }),
            ),
        ]),
        complete(),
        adds("person", &json!({ "name": "Bob" })),
        complete(),
    ]);
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);
    let reader = context_of(Uuid::new_v4(), tenant);

    gear.send(tenant, subject, "chat/t/1").await;
    until("the project", async || {
        Some(gear.nodes(tenant, subject, "project").await).filter(|nodes| !nodes.is_empty())
    })
    .await;
    assert!(model.offers("project"));
    let ann = gear.nodes(tenant, subject, "person").await.remove(0);
    let linked = gear
        .pipeline
        .profile
        .read_node(&reader, None, subject, &ann.node_key)
        .await
        .unwrap();
    assert!(
        linked
            .neighbours
            .iter()
            .any(|group| group.link == "works_on")
    );

    // The kind goes, with the links that name it; added back, it has no node: they were deleted, not hidden. Ann
    // shows no link to one either (the read skips a link to a node it cannot read, so this follows from that).
    let restore = gear.remove_kind(&owner, subject, "project").await;
    gear.schemas
        .change(&owner, subject, &restore)
        .await
        .expect("the host adds the kind back");
    assert!(gear.nodes(tenant, subject, "project").await.is_empty());
    let after = gear
        .pipeline
        .profile
        .read_node(&reader, None, subject, &ann.node_key)
        .await
        .unwrap();
    assert!(after.neighbours.is_empty(), "{after:?}");

    // Removed again, the next message is not offered the kind and is still learned.
    gear.remove_kind(&owner, subject, "project").await;
    gear.send(tenant, subject, "chat/t/2").await;
    until("the second person", async || {
        Some(gear.nodes(tenant, subject, "person").await).filter(|nodes| nodes.len() == 2)
    })
    .await;
    assert!(!model.offers("project"), "the removed kind is not offered");
    gear.stop().await;
}

#[tokio::test]
async fn a_node_of_a_kind_removed_while_its_message_is_planned_is_not_stored() {
    let (reached, release) = (Arc::new(Notify::new()), Arc::new(Semaphore::new(0)));
    let model = Offering::held(
        vec![
            // A valid step and the one the removal will refuse.
            plan(vec![
                tool(
                    "c1",
                    "add",
                    json!({ "kind": "person", "value": { "name": "Eve" }, "confidence": 1.0 }),
                ),
                tool(
                    "c2",
                    "add",
                    json!({ "kind": "project", "value": { "name": "Rust" }, "confidence": 1.0 }),
                ),
            ]),
            complete(),
            adds("person", &json!({ "name": "Bob" })),
            complete(),
        ],
        &reached,
        &release,
    );
    let gear = gear(Arc::clone(&model)).await;
    let (tenant, subject) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = context_of(subject, tenant);

    // The first message is planned over the schema it started with, which has "project".
    gear.send(tenant, subject, "chat/t/1").await;
    tokio::time::timeout(Duration::from_secs(30), reached.notified())
        .await
        .expect("the first message is being planned");
    assert!(
        model.offers("project"),
        "planned over the schema that has the kind"
    );
    let restore = gear.remove_kind(&owner, subject, "project").await;
    release.add_permits(1);

    // The plan adds Eve and a project the schema no longer has. The writer refuses the project and drops the plan
    // whole, Eve with it, and plans the message again over the new schema.
    until("the person", async || {
        Some(gear.nodes(tenant, subject, "person").await).filter(|nodes| !nodes.is_empty())
    })
    .await;
    // The calls since the removal are the replan's, so the tools of the latest one are its catalog's.
    assert!(
        !model.offers("project"),
        "the replan was offered the schema without the kind"
    );
    gear.schemas
        .change(&owner, subject, &restore)
        .await
        .expect("the host adds the kind back");
    // The writer refused the plan, so the message was planned again over the new schema; the only person, Bob, is
    // from that second plan of the first message, and Eve, from the dropped plan, is not stored.
    let [bob] = gear
        .nodes(tenant, subject, "person")
        .await
        .try_into()
        .unwrap();
    assert_eq!(bob.value, json!({ "name": "Bob" }));
    assert_eq!(bob.learned[0].message.as_deref(), Some("chat/t/1"));
    assert!(
        gear.nodes(tenant, subject, "project").await.is_empty(),
        "no project was written for the removed kind"
    );
    gear.stop().await;
}

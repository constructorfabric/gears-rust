use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::time::Instant;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::agent::{AgentMessage, Planner, PlannerCaps};
use super::catalog::Catalog;
use super::processing::{
    ManageDeadlines, Managed, PlanWriter, Processing, ProcessingContexts, ProcessingPorts,
    ProfileSource, Written,
};
use crate::domain::admission::{Admission, AdmissionPorts, AdmissionRules};
use crate::domain::error::DomainError;
use crate::domain::model_client::{
    ModelClient, ModelError, ModelOutput, ModelRequest, ModelResponse, ToolCall, Usage,
};
use crate::domain::plan::{NodeKey, Origin, Plan};
use crate::domain::profile::{Category, Fact, Link, Mark, Profile};
use crate::domain::record_intake::{IntakeEvents, ReceivedRecord};
use crate::domain::sensitive_data::{SensitiveDataCheck, SensitiveDataChecks};
use crate::domain::subject_settings::SubjectSettings;
use crate::test_support::{
    FixedRules, FixedSubjectSettings, RecordingAdmissionEvents, RecordingEvents, context_of,
    example_records, open_rules, processing_context, received_chat_record,
};

pub(super) const TENANT: Uuid = Uuid::from_u128(0x6b1f_0c2a_93d4_4e8f_a1b2_c3d4_e5f6_0718);
pub(super) const SUBJECT: Uuid = Uuid::from_u128(0x2c9e_7a41_5b3f_4d6e_8f90_1a2b_3c4d_5e6f);

/// The screen text example, seen by the test's subject.
pub(super) fn screen_text() -> ReceivedRecord {
    let mut record = example_records()
        .into_iter()
        .find(|example| example["type"] == construct_sdk::gts::SCREEN_TEXT_TYPE)
        .expect("a screen text example");
    record["subject_id"] = json!(SUBJECT);
    let mut seen = received_chat_record(TENANT, SUBJECT);
    construct_sdk::gts::SCREEN_TEXT_TYPE.clone_into(&mut seen.envelope.type_id);
    seen.envelope.provenance = record["provenance"]
        .as_str()
        .expect("a provenance")
        .to_owned();
    seen.envelope.version = record["version"].as_str().expect("a version").to_owned();
    seen.record = record;
    seen
}

pub(super) fn catalog() -> Catalog {
    Catalog::load(crate::domain::profile::profile_schema()).expect("the catalog")
}

pub(super) fn origin() -> Origin {
    Origin::Connector {
        connector: "chat_engine".to_owned(),
        provenance: "chat_engine/thread-42/msg-7".to_owned(),
        version: "v1".to_owned(),
        type_id: construct_sdk::gts::CHAT_MESSAGE_TYPE.to_owned(),
        observed_at: time::OffsetDateTime::UNIX_EPOCH,
    }
}

/// The profile the planner tests read: the person, another person, a project, a commitment the project owns and
/// the link from the other person to the project. Its lines are numbered 1 to 4 for the nodes and 5 for the link.
pub(super) fn profile() -> Profile {
    let key = |tail: &str| NodeKey(format!("construct:{TENANT}:{tail}"));
    let project = key("a7e3f9b1-2c4d-4e6f-8a0b-1c3d5e7f9a2b");
    let priya = key("5d2c8a3e-0f41-4b7a-9c6d-2e8f1a3b4c5d");
    Profile {
        version: Some(7),
        facts: vec![
            Fact {
                node_key: key("c4b6d8e0-1f3a-4c5e-9b7d-0e2f4a6c8e1b"),
                category: Category::ME,
                property: "me".to_owned(),
                value: json!({ "name": "Jane Doe" }),
                owner: None,
            },
            Fact {
                node_key: priya.clone(),
                category: Category::PERSON,
                property: "person".to_owned(),
                value: json!({ "name": "Priya Shah", "space": "work" }),
                owner: None,
            },
            Fact {
                node_key: project.clone(),
                category: Category::PROJECT,
                property: "project".to_owned(),
                value: json!({ "name": "Atlas" }),
                owner: None,
            },
            Fact {
                node_key: key("e1d2c3b4-a596-4877-8695-a4b3c2d1e0f9"),
                category: Category::COMMITMENT,
                property: "commitment".to_owned(),
                value: json!({ "kind": "action", "text": "book the review" }),
                owner: Some(project.clone()),
            },
        ],
        links: vec![Link {
            kind: "works_on".to_owned(),
            from: priya,
            to: project,
            fields: json!({ "role": "lead" }),
        }],
        marks: Vec::new(),
        candidates: Vec::new(),
    }
}

pub(super) fn node_key(number: usize) -> NodeKey {
    profile().facts[number - 1].node_key.clone()
}

pub(super) fn is_new_key(key: &NodeKey) -> bool {
    key.0.starts_with(&format!("construct:{TENANT}:"))
        && profile().facts.iter().all(|fact| fact.node_key != *key)
}

pub(super) type Answer = Result<ModelResponse, ModelError>;

pub(super) fn caps() -> PlannerCaps {
    PlannerCaps {
        max_rounds: NonZeroU32::new(3).expect("rounds"),
        max_tokens: NonZeroU64::new(10_000).expect("tokens"),
    }
}

pub(super) struct ScriptedModel {
    answers: Mutex<VecDeque<Answer>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedModel {
    pub(super) fn answering(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            requests: Mutex::default(),
        })
    }

    pub(super) fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("lock").clone()
    }
}

#[async_trait]
impl ModelClient for ScriptedModel {
    async fn complete(
        &self,
        _: &SecurityContext,
        request: &ModelRequest,
    ) -> Result<ModelResponse, ModelError> {
        self.requests.lock().expect("lock").push(request.clone());
        let mut answers = self.answers.lock().expect("lock");
        if answers.len() > 1 {
            answers.pop_front().expect("an answer")
        } else {
            answers.front().cloned().expect("an answer")
        }
    }
}

pub(super) fn usage(input_tokens: u64) -> Usage {
    Usage {
        input_tokens,
        output_tokens: 20,
    }
}

pub(super) fn tool_calls(calls: &[(&str, Value)], input_tokens: u64) -> ModelResponse {
    ModelResponse {
        output: ModelOutput::ToolCalls(
            calls
                .iter()
                .enumerate()
                .map(|(index, (name, arguments))| ToolCall {
                    id: format!("call_{index}"),
                    name: (*name).to_owned(),
                    arguments: arguments.clone(),
                })
                .collect(),
        ),
        usage: Some(usage(input_tokens)),
    }
}

pub(super) fn done(input_tokens: u64) -> ModelResponse {
    ModelResponse {
        output: ModelOutput::Text("The plan is complete.".to_owned()),
        usage: Some(usage(input_tokens)),
    }
}

/// The processing identity [`Contexts`] gives in every tenant.
pub(super) const CONSTRUCT: Uuid = Uuid::from_u128(0xc0c0);

pub(super) struct Contexts(pub(super) bool);

#[async_trait]
impl ProcessingContexts for Contexts {
    async fn for_tenant(
        &self,
        tenant_id: Uuid,
    ) -> Result<(SecurityContext, AccessScope), DomainError> {
        if self.0 {
            Ok((
                context_of(CONSTRUCT, tenant_id),
                AccessScope::for_tenant(tenant_id),
            ))
        } else {
            Err(DomainError::NotConfigured(
                "no processing identity".to_owned(),
            ))
        }
    }
}

/// The profile of [`profile`], for the test's subject, one version newer on each read. It keeps the subject of the
/// context of each read.
#[derive(Default)]
pub(super) struct Profiles {
    pub(super) failing: bool,
    pub(super) hanging: bool,
    /// The person's forget marks, on every read.
    pub(super) marks: Vec<Mark>,
    /// What every read after the first finds.
    pub(super) later: LaterReads,
    /// Runs once, at the second read, as a change that lands between two reads.
    pub(super) between: Mutex<Option<Between>>,
    pub(super) readers: Mutex<Vec<Uuid>>,
    /// The candidates the profile holds.
    pub(super) candidates: Mutex<Vec<crate::domain::profile::Candidate>>,
}

/// A change that lands between two reads.
pub(super) type Between = Box<dyn FnOnce() + Send>;

/// What a read after the first finds.
#[derive(Default)]
pub(super) enum LaterReads {
    /// The facts of the first.
    #[default]
    Same,
    /// No facts.
    NoFacts,
    /// The same nodes, each with another value.
    OtherValues,
}

#[async_trait]
impl ProfileSource for Profiles {
    async fn read(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        subject_id: Uuid,
    ) -> Result<Profile, DomainError> {
        assert_eq!((tenant_id, subject_id), (TENANT, SUBJECT));
        let reads = {
            let mut readers = self.readers.lock().expect("lock");
            readers.push(ctx.subject_id());
            readers.len() as u64
        };
        if self.hanging {
            std::future::pending::<()>().await;
        }
        if self.failing {
            Err(DomainError::Unavailable("graph storage is down".to_owned()))
        } else {
            if reads == 2
                && let Some(between) = self.between.lock().expect("lock").take()
            {
                between();
            }
            let mut read = Profile {
                marks: self.marks.clone(),
                candidates: self.candidates.lock().expect("lock").clone(),
                ..profile()
            };
            read.version = read.version.map(|first| first + reads - 1);
            match (reads > 1, &self.later) {
                (false, _) | (true, LaterReads::Same) => {}
                (true, LaterReads::NoFacts) => read.facts.clear(),
                (true, LaterReads::OtherValues) => {
                    for fact in &mut read.facts {
                        fact.value = json!({ "name": "Someone else" });
                    }
                }
            }
            Ok(read)
        }
    }
}

/// Answers each write in turn, the last answer for every write past them. It keeps each plan and the subject of the
/// context it was written as.
pub(super) struct Writer {
    pub(super) answers: Mutex<VecDeque<Result<Written, ()>>>,
    pub(super) plans: Mutex<Vec<Plan>>,
    pub(super) deadlines: Mutex<Vec<Instant>>,
    pub(super) writers: Mutex<Vec<Uuid>>,
    pub(super) takes: Duration,
}

impl Writer {
    pub(super) fn answering(answers: &[Result<Written, ()>]) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.iter().copied().collect()),
            plans: Mutex::default(),
            deadlines: Mutex::default(),
            writers: Mutex::default(),
            takes: Duration::ZERO,
        })
    }

    pub(super) fn plans(&self) -> Vec<Plan> {
        self.plans.lock().expect("lock").clone()
    }

    /// The deadline of every write, in order.
    pub(super) fn deadlines(&self) -> Vec<Instant> {
        self.deadlines.lock().expect("lock").clone()
    }

    /// The subject of the context of every write, in order.
    pub(super) fn writers(&self) -> Vec<Uuid> {
        self.writers.lock().expect("lock").clone()
    }
}

#[async_trait]
impl PlanWriter for Writer {
    async fn write_by(
        &self,
        ctx: &SecurityContext,
        plan: &Plan,
        deadline: Instant,
    ) -> Result<Written, DomainError> {
        self.deadlines.lock().expect("lock").push(deadline);
        tokio::time::sleep(self.takes).await;
        self.plans.lock().expect("lock").push(plan.clone());
        self.writers.lock().expect("lock").push(ctx.subject_id());
        let mut answers = self.answers.lock().expect("lock");
        let answer = if answers.len() > 1 {
            answers.pop_front()
        } else {
            answers.front().copied()
        };
        answer
            .expect("an answer")
            .map_err(|()| DomainError::Unavailable("graph storage is down".to_owned()))
    }
}

/// The subject's settings, read after a delay.
struct SlowSettings(std::time::Duration, SubjectSettings);

#[async_trait]
impl crate::domain::subject_settings::SubjectSettingsReader for SlowSettings {
    async fn read(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        key: crate::domain::subject_settings::SubjectKey,
    ) -> Result<SubjectSettings, DomainError> {
        if !self.0.is_zero() {
            tokio::time::sleep(self.0).await;
        }
        FixedSubjectSettings(Ok(self.1)).read(ctx, scope, key).await
    }
}

pub(super) struct Chain {
    pub(super) contexts: bool,
    pub(super) profiles: Arc<Profiles>,
    pub(super) model: Arc<ScriptedModel>,
    pub(super) checks: Vec<Arc<dyn SensitiveDataCheck>>,
    pub(super) settings: SubjectSettings,
    /// How long Admission's read of the subject's settings takes.
    pub(super) settings_delay: std::time::Duration,
    pub(super) rules: Result<AdmissionRules, fn() -> DomainError>,
    pub(super) writer: Arc<Writer>,
    pub(super) events: Arc<RecordingEvents>,
    pub(super) reviews: Arc<crate::test_support::MemoryReviews>,
    pub(super) generations: Arc<crate::test_support::SharedGeneration>,
    /// How many distinct messages make a candidate a node; 1 holds nothing back.
    pub(super) promotion: usize,
}

impl Chain {
    pub(super) fn new(answers: Vec<Answer>, written: &[Result<Written, ()>]) -> Self {
        let events = Arc::new(RecordingEvents::default());
        Self {
            contexts: true,
            profiles: Arc::default(),
            model: ScriptedModel::answering(answers),
            checks: Vec::new(),
            settings: SubjectSettings {
                personalization_enabled: true,
                erasure_in_progress: false,
            },
            settings_delay: std::time::Duration::ZERO,
            rules: Ok(open_rules()),
            writer: Writer::answering(written),
            events,
            reviews: Arc::default(),
            generations: Arc::default(),
            promotion: 1,
        }
    }

    pub(super) async fn process(&self, record: &ReceivedRecord) {
        self.processing().process(record).await;
    }

    pub(super) async fn manage(&self, deadlines: ManageDeadlines) -> Result<Managed, DomainError> {
        self.manage_as(processing_context(TENANT).1, deadlines)
            .await
    }

    /// A manage-facts call by an agent whose scope is `scope`.
    pub(super) async fn manage_as(
        &self,
        scope: AccessScope,
        deadlines: ManageDeadlines,
    ) -> Result<Managed, DomainError> {
        let (ctx, _) = processing_context(TENANT);
        self.processing()
            .manage(&ctx, &scope, &agent_message(), deadlines)
            .await
    }

    /// A manage-facts call for a message that says `message`.
    pub(super) async fn manage_saying(
        &self,
        message: &str,
        deadlines: ManageDeadlines,
    ) -> Result<Managed, DomainError> {
        let (ctx, scope) = processing_context(TENANT);
        let message = AgentMessage {
            message: message.to_owned(),
            ..agent_message()
        };
        self.processing()
            .manage(&ctx, &scope, &message, deadlines)
            .await
    }

    /// The candidates the last write left, which the next read of the profile gives.
    pub(super) fn keep_candidates(&self) {
        let plans = self.writer.plans();
        if let Some(held) = plans.last().and_then(|plan| plan.candidates.clone()) {
            *self.profiles.candidates.lock().expect("lock") = held;
        }
    }

    pub(super) fn processing(&self) -> Processing {
        let events = Arc::clone(&self.events) as Arc<dyn IntakeEvents>;
        Processing::new(
            Planner::new(
                self.model.clone(),
                Arc::new(catalog()),
                Arc::clone(&events),
                caps(),
            ),
            SensitiveDataChecks::new(self.checks.clone(), Arc::clone(&events)),
            Admission::new(AdmissionPorts {
                settings: Arc::new(SlowSettings(self.settings_delay, self.settings)),
                rules: Arc::new(FixedRules(self.rules.clone())),
                events: Arc::new(RecordingAdmissionEvents::default()),
                drops: Arc::clone(&events),
            }),
            ProcessingPorts {
                contexts: Arc::new(Contexts(self.contexts)),
                profiles: Arc::clone(&self.profiles) as Arc<dyn ProfileSource>,
                writer: Arc::clone(&self.writer) as Arc<dyn PlanWriter>,
                events,
                reviews: Arc::clone(&self.reviews) as _,
                generations: Arc::clone(&self.generations) as _,
            },
            2,
        )
        .with_promotion(self.promotion)
    }

    pub(super) fn reads(&self) -> usize {
        self.profiles.readers.lock().expect("lock").len()
    }

    /// The subject of the context of every profile read, in order.
    pub(super) fn readers(&self) -> Vec<Uuid> {
        self.profiles.readers.lock().expect("lock").clone()
    }
}

pub(super) fn adding_rust(plans: usize) -> Vec<Answer> {
    (0..plans)
        .flat_map(|_| {
            [
                Ok(tool_calls(
                    &[(
                        "add",
                        json!({ "kind": "project", "value": { "name": "Orion" }, "confidence": 0.8 }),
                    )],
                    900,
                )),
                Ok(done(950)),
            ]
        })
        .collect()
}

pub(super) const AGENT: Uuid = Uuid::from_u128(0xa6e7);

pub(super) fn agent_message() -> AgentMessage {
    AgentMessage {
        tenant_id: TENANT,
        subject_id: SUBJECT,
        agent: AGENT,
        message: "I also know Rust.".to_owned(),
        conversation: String::new(),
    }
}

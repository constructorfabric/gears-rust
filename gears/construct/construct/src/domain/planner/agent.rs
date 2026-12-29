use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use tokio::time::{Instant, timeout_at};

use construct_sdk::gts::SCREEN_TEXT_TYPE;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::catalog::{Catalog, Catalogs};
use super::draft::PlanDraft;
use super::processing::ADDING_TYPES;
use super::prompt::{UnusableRecord, instructions, message_input, record_input};
use crate::domain::model_client::{
    AnswerKind, Message, ModelClient, ModelError, ModelOutput, ModelRequest,
};
use crate::domain::plan::{Origin, Plan};
use crate::domain::profile::Profile;
use crate::domain::record_intake::{
    DropEvent, DropReason, DropStage, IntakeEvents, ReceivedRecord,
};
use crate::domain::subject_settings::SubjectKey;

/// Text runs to about this many bytes a token. A record whose input is longer than this many bytes for each token of
/// the cap cannot be read within the cap, and is dropped before any model call.
const BYTES_PER_TOKEN: u64 = 4;

/// The most tokens one round may answer with: tool calls or one line, with room for reasoning before them. A model
/// service may refuse a larger limit, so the token cap of a record does not reach the answer of one round.
const MAX_ANSWER_TOKENS: u32 = 16_384;

/// The highest confidence a step of a screen text carries: what the person saw is less sure than what they said.
pub(super) const SCREEN_TEXT_CONFIDENCE: f32 = 0.7;

/// The planner's caps for one record: rounds of model calls, and tokens summed over all rounds.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannerCaps {
    pub max_rounds: NonZeroU32,
    pub max_tokens: NonZeroU64,
}

/// What the subject told an agent, with the agent's recent conversation, for the planner to decide on.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMessage {
    pub tenant_id: Uuid,
    pub subject_id: Uuid,
    pub agent: Uuid,
    pub message: String,
    pub conversation: String,
}

/// Runs the model over a record and a profile until it answers without tool calls, within the caps.
#[domain_model]
pub struct Planner {
    model: Arc<dyn ModelClient>,
    catalog: Arc<Catalog>,
    /// Each person's own catalog; without it every person has `catalog`.
    catalogs: Option<Arc<Catalogs>>,
    events: Arc<dyn IntakeEvents>,
    caps: PlannerCaps,
}

impl std::fmt::Debug for Planner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Planner")
            .field("caps", &self.caps)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
enum Failure {
    NoSubject,
    /// The person's schema could not be read.
    Schema,
    Unusable(UnusableRecord),
    Model(&'static str),
    RoundCap,
    TokenCap,
}

impl Failure {
    fn reason(self) -> DropReason {
        match self {
            Self::NoSubject | Self::Schema | Self::Unusable(_) => DropReason::ProcessingFailed,
            Self::Model(_) => DropReason::ModelFailed,
            Self::RoundCap => DropReason::RoundCap,
            Self::TokenCap => DropReason::TokenCap,
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::NoSubject => "no_subject",
            Self::Schema => "schema_unavailable",
            Self::Unusable(unusable) => unusable.kind(),
            Self::Model(kind) => kind,
            Self::RoundCap | Self::TokenCap => self.reason().name(),
        }
    }
}

fn model_failure(error: &ModelError) -> Failure {
    Failure::Model(match error {
        ModelError::Timeout => "model_timeout",
        ModelError::Unavailable(_) => "model_unavailable",
        ModelError::Refused(_) => "model_refused",
        ModelError::BadAnswer(_) => "model_bad_answer",
        ModelError::InvalidRequest(_) => "model_invalid_request",
    })
}

impl Planner {
    /// A planner over `model`, with the person types in `catalog`; drops go to `events`.
    #[must_use]
    pub fn new(
        model: Arc<dyn ModelClient>,
        catalog: Arc<Catalog>,
        events: Arc<dyn IntakeEvents>,
        caps: PlannerCaps,
    ) -> Self {
        Self {
            model,
            catalog,
            catalogs: None,
            events,
            caps,
        }
    }

    /// The same planner over each person's own schema, from `catalogs`, instead of one catalog for everyone.
    #[must_use]
    pub fn with_catalogs(mut self, catalogs: Arc<Catalogs>) -> Self {
        self.catalogs = Some(catalogs);
        self
    }

    /// The catalog of the person `key`: the schema they have now, which the whole of one record or message is then
    /// planned over, even when the host changes it meanwhile.
    async fn catalog_of(&self, key: SubjectKey) -> Result<Arc<Catalog>, Failure> {
        match &self.catalogs {
            Some(catalogs) => catalogs.of(key).await.map_err(|error| {
                tracing::warn!(%error, "the person's schema could not be read");
                Failure::Schema
            }),
            None => Ok(Arc::clone(&self.catalog)),
        }
    }

    /// The catalog of the person `key`, for the steps after planning.
    ///
    /// # Errors
    ///
    /// The drop reason when the person's schema cannot be read.
    pub async fn catalog_for(&self, key: SubjectKey) -> Result<Arc<Catalog>, DropReason> {
        self.catalog_of(key).await.map_err(Failure::reason)
    }

    /// The plan for `record` over `profile`. `None` means the record was dropped, and its drop event has been sent.
    ///
    /// @cpt-dod:cpt-cf-construct-dod-planner-loop:p1
    pub async fn plan(
        &self,
        ctx: &SecurityContext,
        record: &ReceivedRecord,
        profile: Profile,
    ) -> Option<Plan> {
        match self.run(ctx, record, profile).await {
            Ok(plan) => Some(plan),
            Err(failure) => {
                tracing::warn!(
                    event = "planner_dropped_record",
                    tenant_id = %record.tenant_id,
                    record_type = %record.envelope.type_id,
                    kind = failure.kind(),
                    "planner dropped a record"
                );
                self.events.dropped(DropEvent::for_record(
                    record,
                    DropStage::Planner,
                    failure.reason(),
                ));
                None
            }
        }
    }

    /// The plan for what the subject told an agent, over `profile`. A failure answers its drop reason and sends no
    /// drop event: there is no record to name, so the caller reports it.
    ///
    /// # Errors
    ///
    /// The drop reason when a cap is hit or a model call fails.
    pub async fn plan_message(
        &self,
        ctx: &SecurityContext,
        message: &AgentMessage,
        profile: Profile,
        until: Option<Instant>,
    ) -> Result<Plan, DropReason> {
        let catalog = match self
            .catalog_of(SubjectKey {
                tenant_id: message.tenant_id,
                subject_id: message.subject_id,
            })
            .await
        {
            Ok(catalog) => catalog,
            Err(failure) => return Err(failure.reason()),
        };
        let draft = PlanDraft::new(&catalog, profile);
        let input = message_input(message, &draft.numbered_profile());
        match self
            .converse(ctx, message.subject_id, &catalog, draft, input, until)
            .await
        {
            Ok(draft) => Ok(draft.finish(
                message.tenant_id,
                message.subject_id,
                Origin::Agent {
                    agent: message.agent,
                },
            )),
            Err(failure) => {
                tracing::warn!(
                    event = "planner_dropped_message",
                    tenant_id = %message.tenant_id,
                    kind = failure.kind(),
                    "planner dropped what a subject told an agent"
                );
                Err(failure.reason())
            }
        }
    }

    async fn run(
        &self,
        ctx: &SecurityContext,
        record: &ReceivedRecord,
        profile: Profile,
    ) -> Result<Plan, Failure> {
        let subject_id = record.envelope.subject_id.ok_or(Failure::NoSubject)?;
        let catalog = self
            .catalog_of(SubjectKey {
                tenant_id: record.tenant_id,
                subject_id,
            })
            .await?;
        let draft = PlanDraft::new(&catalog, profile);
        let draft = if ADDING_TYPES.contains(&record.envelope.type_id.as_str()) {
            draft.for_guess()
        } else {
            draft.for_message(&record.connector, &record.envelope.provenance)
        };
        let input = record_input(record, &draft.numbered_profile()).map_err(Failure::Unusable)?;
        let mut plan = self
            .converse(ctx, subject_id, &catalog, draft, input, None)
            .await?
            .finish(record.tenant_id, subject_id, origin(record));
        if let Some(cap) = confidence_cap(record) {
            for step in &mut plan.steps {
                step.confidence = step.confidence.map(|confidence| confidence.min(cap));
            }
        }
        Ok(plan)
    }

    /// Talks to the model over `input` in rounds until it answers without tool calls, and gives back the draft its
    /// tool calls built. Every call names `subject_id`, the person the input is about.
    async fn converse<'a>(
        &self,
        ctx: &SecurityContext,
        subject_id: Uuid,
        catalog: &Catalog,
        mut draft: PlanDraft<'a>,
        input: String,
        until: Option<Instant>,
    ) -> Result<PlanDraft<'a>, Failure> {
        let input_bytes = u64::try_from(input.len()).unwrap_or(u64::MAX);
        if input_bytes > self.caps.max_tokens.get().saturating_mul(BYTES_PER_TOKEN) {
            return Err(Failure::TokenCap);
        }
        let mut request = ModelRequest {
            messages: vec![Message::System(instructions(catalog)), Message::User(input)],
            tools: draft.tools(),
            answer: AnswerKind::Text,
            max_output_tokens: None,
            subject_id,
        };
        let mut tokens: u64 = 0;
        for _ in 0..self.caps.max_rounds.get() {
            if cut_short(until, &draft) {
                return Ok(draft);
            }
            let remaining = self.caps.max_tokens.get().saturating_sub(tokens);
            if remaining == 0 {
                return Err(Failure::TokenCap);
            }
            request.max_output_tokens = Some(
                u32::try_from(remaining)
                    .map_or(MAX_ANSWER_TOKENS, |left| left.min(MAX_ANSWER_TOKENS)),
            );
            let response = {
                let answer = self.model.complete(ctx, &request);
                tokio::pin!(answer);
                match until {
                    Some(until) => match timeout_at(until, &mut answer).await {
                        Ok(response) => response,
                        Err(_) if !draft.steps.is_empty() => {
                            cut_short_log(&draft);
                            return Ok(draft);
                        }
                        // Nothing is built yet, so there is nothing to keep: the caller's own deadline ends the wait.
                        Err(_) => answer.await,
                    },
                    None => answer.await,
                }
            }
            .map_err(|error| model_failure(&error))?;
            let usage = response.usage.ok_or(Failure::Model("model_no_usage"))?;
            tokens = tokens
                .saturating_add(usage.input_tokens)
                .saturating_add(usage.output_tokens);
            if tokens > self.caps.max_tokens.get() {
                return Err(Failure::TokenCap);
            }
            let calls = match response.output {
                ModelOutput::Text(_) => return Ok(draft),
                ModelOutput::Structured(_) => {
                    return Err(Failure::Model("model_structured_answer"));
                }
                ModelOutput::ToolCalls(calls) => calls,
            };
            let results: Vec<Message> = calls
                .iter()
                .map(|call| Message::ToolResult {
                    call_id: call.id.clone(),
                    content: draft
                        .apply(call)
                        .unwrap_or_else(|refusal| refusal.to_string()),
                })
                .collect();
            request.messages.push(Message::Assistant {
                text: None,
                tool_calls: calls,
            });
            request.messages.extend(results);
        }
        Err(Failure::RoundCap)
    }
}

/// Whether the planning time is over and the draft holds steps worth keeping.
fn cut_short(until: Option<Instant>, draft: &PlanDraft<'_>) -> bool {
    let over = until.is_some_and(|until| Instant::now() >= until);
    let keep = over && !draft.steps.is_empty();
    if keep {
        cut_short_log(draft);
    }
    keep
}

fn cut_short_log(draft: &PlanDraft<'_>) {
    tracing::warn!(
        event = "planner_cut_short",
        steps = draft.steps.len(),
        "planning ran out of time; the steps made so far are kept"
    );
}

/// The highest confidence a step may carry for `record`: [`SCREEN_TEXT_CONFIDENCE`] for a screen text, else the
/// record's own `confidence`, when its payload has one, as a fact candidate does.
fn confidence_cap(record: &ReceivedRecord) -> Option<f32> {
    if record.envelope.type_id == SCREEN_TEXT_TYPE {
        return Some(SCREEN_TEXT_CONFIDENCE);
    }
    record
        .record
        .pointer("/payload/confidence")
        .and_then(|confidence| serde_json::from_value(confidence.clone()).ok())
}

fn origin(record: &ReceivedRecord) -> Origin {
    Origin::Connector {
        connector: record.connector.clone(),
        provenance: record.envelope.provenance.clone(),
        version: record.envelope.version.clone(),
        type_id: record.envelope.type_id.clone(),
        observed_at: record.envelope.observed_at,
    }
}

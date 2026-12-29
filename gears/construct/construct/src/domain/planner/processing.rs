use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use construct_sdk::gts::{CHAT_MESSAGE_TYPE, ENRICHMENT_FACT_CANDIDATE_TYPE, SCREEN_TEXT_TYPE};
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use tokio::time::{Instant, timeout, timeout_at};

use super::agent::{AgentMessage, Planner};
use super::candidates::{PROMOTION_SIGNALS, gate, signal};
use crate::domain::admission::{Admission, AdmissionOutcome};
use crate::domain::deletion::ProfileGenerations;
use crate::domain::error::DomainError;
use crate::domain::plan::{Change, NodeKey, Plan};
use crate::domain::profile::{Candidate, Fact, Profile, owned_by, ownership};
use crate::domain::profile_writes::{WRITE_BUDGET, WRITER_LIMIT};
use crate::domain::record_intake::{
    DropEvent, DropReason, DropStage, IntakeEvents, ReceivedRecord, RecordKey,
};
use crate::domain::review_queue::FactsUnderReview;
use crate::domain::sensitive_data::{Checked, SensitiveDataChecks};
use crate::domain::subject_settings::SubjectKey;

/// The record types the planner decides on. A mastery record is stored as it is, by its own story, and never reaches
/// the model.
const PLANNED_TYPES: [&str; 3] = [
    CHAT_MESSAGE_TYPE,
    SCREEN_TEXT_TYPE,
    ENRICHMENT_FACT_CANDIDATE_TYPE,
];

/// The record types whose plans only add: a fact candidate is a connector's guess, and a screen text is what the
/// person saw, not what they said, so neither takes a value away.
pub(super) const ADDING_TYPES: [&str; 2] = [SCREEN_TEXT_TYPE, ENRICHMENT_FACT_CANDIDATE_TYPE];

/// How long before the end of the budget the planner stops, for the checks and the admission of what it made.
const CHECKS_MARGIN: Duration = Duration::from_secs(4);

/// The chat message role of the subject's own messages.
const USER_ROLE: &str = "user";

/// Reads a subject's profile and its version from graph storage.
///
/// It checks only that the subject is in the context's tenant. Whether the caller may read this subject's profile is
/// decided before it is called.
#[async_trait]
pub trait ProfileSource: Send + Sync {
    /// # Errors
    ///
    /// When the profile cannot be read. The record is then dropped.
    async fn read(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        subject_id: Uuid,
    ) -> Result<Profile, DomainError>;
}

/// What writing an admitted plan gave.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    Stored,
    /// The profile changed after the plan was built on it, and nothing was stored.
    Conflict,
}

/// Stores an admitted plan in one write, expecting the profile version the plan was built on.
///
/// It checks only that the subject is in the context's tenant. Whether the caller may change this subject's profile is
/// decided before it is called.
#[async_trait]
pub trait PlanWriter: Send + Sync {
    /// [`Self::write_by`] with [`WRITER_LIMIT`] from now, for a write no caller waits on.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::write_by`]. The record is then dropped.
    async fn write(&self, ctx: &SecurityContext, plan: &Plan) -> Result<Written, DomainError> {
        self.write_by(ctx, plan, Instant::now() + WRITER_LIMIT)
            .await
    }

    /// Stores `plan` by `deadline`: no call to the store and no resend starts once it passed, and a call still
    /// running then is cut.
    ///
    /// # Errors
    ///
    /// When the write cannot run. [`DomainError::Unavailable`] when `deadline` passed before the plan was sent:
    /// nothing was written. [`DomainError::WriteUnknown`] when the plan was sent and its result is unknown, also when
    /// `deadline` passed after the send.
    async fn write_by(
        &self,
        ctx: &SecurityContext,
        plan: &Plan,
        deadline: Instant,
    ) -> Result<Written, DomainError>;
}

/// The security context and the scope processing runs under for a tenant. Intake hands off no context: the
/// connector's token can expire before processing runs.
#[async_trait]
pub trait ProcessingContexts: Send + Sync {
    /// # Errors
    ///
    /// When no context can be built for the tenant. The record is then dropped.
    async fn for_tenant(
        &self,
        tenant_id: Uuid,
    ) -> Result<(SecurityContext, AccessScope), DomainError>;
}

/// The collaborators of processing.
#[domain_model]
pub struct ProcessingPorts {
    pub contexts: Arc<dyn ProcessingContexts>,
    pub profiles: Arc<dyn ProfileSource>,
    pub writer: Arc<dyn PlanWriter>,
    pub events: Arc<dyn IntakeEvents>,
    pub reviews: Arc<dyn FactsUnderReview>,
    /// The subjects' profile generations, against which a record's own is
    /// checked.
    pub generations: Arc<dyn ProfileGenerations>,
}

/// Takes one received record through the planner, the sensitive-data checks, Admission and the writer. A write
/// conflict reruns the chain on the new profile, at most `max_reruns` times.
#[domain_model]
pub struct Processing {
    planner: Planner,
    checks: SensitiveDataChecks,
    admission: Admission,
    ports: ProcessingPorts,
    max_reruns: u32,
    /// How many distinct messages a candidate needs to become a node.
    promotion: usize,
}

#[derive(Clone, Copy)]
enum Failure {
    Schema,
    NotPlanned,
    NoContext,
    ProfileRead,
    ReviewRead,
    AdmissionRead,
    ErasedSinceTaken,
    Write,
    RerunLimit,
}

impl Failure {
    fn stage(self) -> DropStage {
        match self {
            Self::NotPlanned
            | Self::NoContext
            | Self::ProfileRead
            | Self::ReviewRead
            | Self::Schema => DropStage::Planner,
            Self::AdmissionRead | Self::ErasedSinceTaken => DropStage::Admission,
            Self::Write | Self::RerunLimit => DropStage::Writer,
        }
    }

    fn reason(self) -> DropReason {
        match self {
            Self::RerunLimit => DropReason::RerunLimit,
            Self::NotPlanned => DropReason::NotPlanned,
            Self::ErasedSinceTaken => DropReason::ErasedSinceTaken,
            _ => DropReason::ProcessingFailed,
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::NotPlanned | Self::RerunLimit | Self::ErasedSinceTaken => self.reason().name(),
            Self::NoContext => "no_context",
            Self::Schema => "schema_unavailable",
            Self::ProfileRead => "profile_read_failed",
            Self::ReviewRead => "review_read_failed",
            Self::AdmissionRead => "admission_read_failed",
            Self::Write => "write_failed",
        }
    }
}

/// What a manage-facts call stored, counted by the steps of the written plan: the writer stores a plan whole or not
/// at all.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Changes {
    pub added: usize,
    pub replaced: usize,
    pub removed: usize,
}

impl Changes {
    fn of(plan: &Plan) -> Self {
        plan.steps
            .iter()
            .fold(Self::default(), |changes, step| match step.change {
                Change::AddEntity { .. } | Change::AddProperty { .. } | Change::AddLink { .. } => {
                    Self {
                        added: changes.added + 1,
                        ..changes
                    }
                }
                Change::ReplaceEntity { .. } | Change::ReplaceProperty { .. } => Self {
                    replaced: changes.replaced + 1,
                    ..changes
                },
                Change::RemoveEntity { .. }
                | Change::RemoveProperty { .. }
                | Change::RemoveLink { .. } => Self {
                    removed: changes.removed + 1,
                    ..changes
                },
            })
    }
}

/// Why a manage-facts call stored nothing. No reason names a blocked or redacted value.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NothingStored {
    /// The message held nothing to store, or every value it held was blocked.
    NoChange,
    /// The deadline of the steps before the write passed, and nothing is stored.
    Timeout,
    /// Every step touched a fact under an open review request.
    UnderReview,
    /// What the message said fits a kind and matches nothing stored, so it is held as a candidate and not shown yet.
    Held,
    Dropped(DropReason),
}

impl NothingStored {
    /// The reason's name in the answer and in logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoChange => "no_change",
            Self::Timeout => "timeout",
            Self::UnderReview => "under_review",
            Self::Held => "held",
            Self::Dropped(reason) => reason.name(),
        }
    }
}

/// When a manage-facts call must have done its steps, so the caller hears how the call ended.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManageDeadlines {
    /// The end of the steps before the write.
    pub before_write: Instant,
    /// The end of the write.
    pub answer: Instant,
}

/// What a manage-facts call did.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Managed {
    Stored(Changes),
    NothingStored(NothingStored),
}

/// A plan ready to write, or why there is none.
enum Prepared {
    Write(Box<Plan>),
    Nothing(NothingStored),
}

/// How one run of the chain ended without a failure of its own.
enum Run {
    /// Stored, nothing to store, or dropped by a stage that sent its own drop event.
    Done,
    Conflict,
    /// A plan that only names held facts again lost a write conflict; it is written again on a new read, without
    /// the model.
    RestateConflict(Box<Restating>),
}

/// A plan that only names held facts again, with those facts as the planner read them.
struct Restating {
    plan: Plan,
    held: Vec<Fact>,
}

/// The facts and the candidates the planner read.
struct Held {
    facts: Vec<Fact>,
    candidates: Vec<Candidate>,
}

impl Processing {
    #[must_use]
    pub fn new(
        planner: Planner,
        checks: SensitiveDataChecks,
        admission: Admission,
        ports: ProcessingPorts,
        max_reruns: u32,
    ) -> Self {
        Self {
            planner,
            checks,
            admission,
            ports,
            max_reruns,
            promotion: PROMOTION_SIGNALS,
        }
    }

    /// The same processing with a candidate becoming a node at `promotion` distinct messages.
    #[must_use]
    pub fn with_promotion(mut self, promotion: usize) -> Self {
        self.promotion = promotion;
        self
    }

    /// Holds what `plan` adds as candidates, as [`gate`] does, over the candidates `held` the profile has.
    async fn hold(
        &self,
        plan: &mut Plan,
        held: &[Candidate],
        signal: &str,
    ) -> Result<(), DropReason> {
        if self.promotion <= 1 {
            return Ok(());
        }
        let catalog = self
            .planner
            .catalog_for(SubjectKey {
                tenant_id: plan.tenant_id,
                subject_id: plan.subject_id,
            })
            .await?;
        gate(&catalog, plan, held, signal, self.promotion);
        Ok(())
    }

    /// Processes `record` to its end: stored, or dropped with its drop event.
    ///
    /// @cpt-dod:cpt-cf-construct-dod-planner-processing:p1
    pub async fn process(&self, record: &ReceivedRecord) {
        if let Err(failure) = self.process_or_fail(record).await {
            tracing::warn!(
                event = "processing_dropped_record",
                tenant_id = %record.tenant_id,
                record_type = %record.envelope.type_id,
                kind = failure.kind(),
                "processing dropped a record"
            );
            self.ports.events.dropped(DropEvent::for_record(
                record,
                failure.stage(),
                failure.reason(),
            ));
        }
    }

    async fn process_or_fail(&self, record: &ReceivedRecord) -> Result<(), Failure> {
        if !PLANNED_TYPES.contains(&record.envelope.type_id.as_str()) || !from_the_subject(record) {
            return Err(Failure::NotPlanned);
        }
        let subject_id = record.envelope.subject_id.ok_or(Failure::NotPlanned)?;
        let (ctx, scope) = self
            .ports
            .contexts
            .for_tenant(record.tenant_id)
            .await
            .map_err(|_| Failure::NoContext)?;
        let mut restating: Option<Box<Restating>> = None;
        for _ in 0..=self.max_reruns {
            let run = match restating.take() {
                Some(restating) => {
                    self.restate_again(&ctx, &scope, record, subject_id, *restating)
                        .await?
                }
                None => self.run(&ctx, &scope, record, subject_id).await?,
            };
            match run {
                Run::Done => return Ok(()),
                Run::Conflict => {}
                Run::RestateConflict(again) => restating = Some(again),
            }
        }
        Err(Failure::RerunLimit)
    }

    /// Writes a plan that only names held facts again on a new read of the profile, without the model: only the
    /// facts it named that still hold the value the planner read and are not under review, through the erasure
    /// check and Admission as the first write; nothing when none is left.
    async fn restate_again(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        record: &ReceivedRecord,
        subject_id: Uuid,
        Restating { mut plan, held }: Restating,
    ) -> Result<Run, Failure> {
        let profile = self
            .ports
            .profiles
            .read(ctx, record.tenant_id, subject_id)
            .await
            .map_err(|_| Failure::ProfileRead)?;
        plan.profile_version = profile.version;
        // @cpt-begin:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-bear-out
        plan.restated.retain(|key| {
            let read = |facts: &[Fact]| {
                facts
                    .iter()
                    .find(|fact| &fact.node_key == key)
                    .map(|fact| (fact.property.clone(), fact.value.clone()))
            };
            read(&profile.facts).is_some_and(|now| read(&held) == Some(now))
        });
        if plan.stores_nothing() {
            return Ok(Run::Done);
        }
        let owners = ownership(&profile.facts);
        self.skip_under_review(scope, &mut plan, &owners)
            .await
            .map_err(|_| Failure::ReviewRead)?;
        if plan.stores_nothing() {
            return Ok(Run::Done);
        }
        let held = Held {
            facts: held,
            candidates: profile.candidates,
        };
        let run = self
            .admit_and_write(ctx, scope, record, subject_id, plan, &[], held)
            .await;
        // @cpt-end:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-bear-out
        run
    }

    async fn run(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        record: &ReceivedRecord,
        subject_id: Uuid,
    ) -> Result<Run, Failure> {
        let profile = self
            .ports
            .profiles
            .read(ctx, record.tenant_id, subject_id)
            .await
            .map_err(|_| Failure::ProfileRead)?;
        let owners = ownership(&profile.facts);
        let held = Held {
            facts: profile.facts.clone(),
            candidates: profile.candidates.clone(),
        };
        let Some(mut plan) = self.planner.plan(ctx, record, profile).await else {
            return Ok(Run::Done);
        };
        if ADDING_TYPES.contains(&record.envelope.type_id.as_str()) {
            keep_additions(&mut plan, record);
        }
        if plan.stores_nothing() {
            return Ok(Run::Done);
        }
        self.skip_under_review(scope, &mut plan, &owners)
            .await
            .map_err(|err| {
                tracing::warn!(
                    tenant_id = %record.tenant_id,
                    %subject_id,
                    error = %err,
                    "processing could not read the facts under review"
                );
                Failure::ReviewRead
            })?;
        if plan.stores_nothing() {
            return Ok(Run::Done);
        }
        let Checked::Verdicts(verdicts) = self.checks.run(&plan).await else {
            return Ok(Run::Done);
        };
        self.admit_and_write(ctx, scope, record, subject_id, plan, &verdicts, held)
            .await
    }

    /// The erasure check, Admission and the write of `plan`; `held` is what the planner read: its candidates
    /// gate what the plan adds, and its facts are kept for a restating plan that loses a conflict.
    #[expect(
        clippy::too_many_arguments,
        reason = "the record's context and the plan with what it was planned on"
    )]
    async fn admit_and_write(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        record: &ReceivedRecord,
        subject_id: Uuid,
        plan: Plan,
        verdicts: &[crate::domain::sensitive_data::Verdict],
        held: Held,
    ) -> Result<Run, Failure> {
        // @cpt-begin:cpt-cf-construct-algo-erasure-generation:p1:inst-generation-admit
        // A record taken before an erasure is never stored after it: once the
        // erasure moved the subject's generation on, the record is dropped,
        // also when the subject turned personalization on again. An erasure
        // marked after this read stops the write at Admission's settings read
        // or waits it out.
        let current = self
            .ports
            .generations
            .generation(SubjectKey {
                tenant_id: record.tenant_id,
                subject_id,
            })
            .await
            .map_err(|_| Failure::AdmissionRead)?;
        if current > record.generation {
            return Err(Failure::ErasedSinceTaken);
        }
        // @cpt-end:cpt-cf-construct-algo-erasure-generation:p1:inst-generation-admit
        let admitted = match self
            .admit(ctx, scope, plan, verdicts)
            .await
            .map_err(|_| Failure::AdmissionRead)?
        {
            AdmissionOutcome::Admitted(admitted) => admitted.plan,
            AdmissionOutcome::Dropped(_) => return Ok(Run::Done),
        };
        let mut admitted = admitted;
        self.hold(
            &mut admitted,
            &held.candidates,
            &signal(&record.connector, RecordKey::of_record(record).as_str()),
        )
        .await
        .map_err(|_| Failure::Schema)?;
        if admitted.stores_nothing() {
            return Ok(Run::Done);
        }
        match self
            .write(ctx, &admitted)
            .await
            .map_err(|_| Failure::Write)?
        {
            Written::Stored => Ok(Run::Done),
            Written::Conflict if admitted.steps.is_empty() && admitted.candidates.is_none() => {
                Ok(Run::RestateConflict(Box::new(Restating {
                    plan: admitted,
                    held: held.facts,
                })))
            }
            Written::Conflict => Ok(Run::Conflict),
        }
    }

    /// Takes what a subject told an agent through the planner, the checks, Admission and the writer, under the
    /// processing context and scope of the message's tenant. The steps before the write end by
    /// `deadlines.before_write`, and nothing is stored when they run out. The write ends by `deadlines.answer`; one it
    /// cuts after the plan was sent answers unavailable with its result unknown, never that nothing changed. A conflict
    /// plans again on a new read while time is left, at most `max_reruns` times.
    ///
    /// # Errors
    ///
    /// When the profile, the subject's settings, the tenant's rules or the write cannot be reached, and when the
    /// write runs out of time.
    ///
    /// @cpt-dod:cpt-cf-construct-dod-planner-manage:p1
    pub async fn manage(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        message: &AgentMessage,
        deadlines: ManageDeadlines,
    ) -> Result<Managed, DomainError> {
        for _ in 0..=self.max_reruns {
            let Ok(prepared) = timeout_at(
                deadlines.before_write,
                self.prepare(ctx, scope, message, deadlines.before_write),
            )
            .await
            else {
                tracing::warn!(
                    event = "manage_timed_out",
                    "the steps before the write ran out of time; nothing is stored"
                );
                return Ok(nothing_stored(message, NothingStored::Timeout));
            };
            let plan = match prepared? {
                Prepared::Write(plan) => *plan,
                Prepared::Nothing(nothing) => return Ok(nothing_stored(message, nothing)),
            };
            match self
                .ports
                .writer
                .write_by(ctx, &plan, deadlines.answer)
                .await?
            {
                Written::Stored if plan.steps.is_empty() => {
                    return Ok(nothing_stored(message, NothingStored::Held));
                }
                Written::Stored => return Ok(Managed::Stored(Changes::of(&plan))),
                Written::Conflict => {}
            }
        }
        Ok(nothing_stored(
            message,
            NothingStored::Dropped(DropReason::RerunLimit),
        ))
    }

    async fn prepare(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        message: &AgentMessage,
        before_write: Instant,
    ) -> Result<Prepared, DomainError> {
        let profile = self
            .ports
            .profiles
            .read(ctx, message.tenant_id, message.subject_id)
            .await?;
        let owners = ownership(&profile.facts);
        let held = profile.candidates.clone();
        // The planner stops a little before the budget ends, so the checks and the admission still have time
        // for the steps it made.
        let plan_by = before_write.checked_sub(CHECKS_MARGIN);
        let mut plan = match self
            .planner
            .plan_message(ctx, message, profile, plan_by)
            .await
        {
            Ok(plan) => plan,
            Err(reason) => return Ok(Prepared::Nothing(NothingStored::Dropped(reason))),
        };
        if plan.steps.is_empty() {
            return Ok(Prepared::Nothing(NothingStored::NoChange));
        }
        // The open requests are Construct's own, read as Construct: under
        // the agent's scope a request the scope does not reach would not
        // freeze its fact.
        let (_, construct) = self.ports.contexts.for_tenant(message.tenant_id).await?;
        self.skip_under_review(&construct, &mut plan, &owners)
            .await?;
        if plan.steps.is_empty() {
            return Ok(Prepared::Nothing(NothingStored::UnderReview));
        }
        let Checked::Verdicts(verdicts) = self.checks.run(&plan).await else {
            return Ok(Prepared::Nothing(NothingStored::Dropped(
                DropReason::CheckFailed,
            )));
        };
        let admitted = match self.admit(ctx, scope, plan, &verdicts).await? {
            AdmissionOutcome::Admitted(admitted) => admitted.plan,
            AdmissionOutcome::Dropped(reason) => {
                return Ok(Prepared::Nothing(NothingStored::Dropped(reason)));
            }
        };
        let mut admitted = admitted;
        if let Err(reason) = self
            .hold(
                &mut admitted,
                &held,
                &signal(&format!("agent:{}", message.agent), &message.message),
            )
            .await
        {
            return Ok(Prepared::Nothing(NothingStored::Dropped(reason)));
        }
        if admitted.steps.is_empty() && admitted.candidates.is_none() {
            return Ok(Prepared::Nothing(NothingStored::NoChange));
        }
        Ok(Prepared::Write(Box::new(admitted)))
    }
}

impl Processing {
    /// Admission, answered within [`WRITE_BUDGET`]. The write follows at
    /// once, so a plan admitted on the subject's settings starts its write
    /// within the budget of that read, as an erasure's wait counts on: a read
    /// that answers later, possibly from before the erasure's mark, admits
    /// nothing.
    async fn admit(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        plan: Plan,
        verdicts: &[crate::domain::sensitive_data::Verdict],
    ) -> Result<AdmissionOutcome, DomainError> {
        timeout(
            WRITE_BUDGET,
            self.admission.admit(ctx, scope, plan, verdicts),
        )
        .await
        .unwrap_or_else(|_| {
            Err(DomainError::Unavailable(format!(
                "Admission did not answer within {WRITE_BUDGET:?}; nothing is written"
            )))
        })
    }

    /// Write `plan`, awaiting the writer for at most [`WRITER_LIMIT`], so an
    /// erasure that waits out every write admitted before its mark waits out
    /// this one too. Past the limit the write may still land; the record is
    /// dropped as unwritten, which the erasure's second removal covers.
    async fn write(&self, ctx: &SecurityContext, plan: &Plan) -> Result<Written, DomainError> {
        timeout(WRITER_LIMIT, self.ports.writer.write(ctx, plan))
            .await
            .unwrap_or_else(|_| {
                Err(DomainError::Unavailable(format!(
                    "the profile write did not end within {WRITER_LIMIT:?}; it may have landed"
                )))
            })
    }

    /// Drops every step of `plan` that would change or remove a fact under an
    /// open review request, remove a node that owns one (a removal takes what
    /// the node owns with it), or add a property to it, and every such fact
    /// from the nodes its record names again. The planner still sees
    /// the fact, so the model does not add it again. `construct` is
    /// Construct's own scope in the plan's tenant.
    ///
    /// The open requests are read here, outside the write's compare-and-set,
    /// and opening a request does not move the profile's version. So a flag
    /// that lands between this read and the write does not stop the write;
    /// the request then points at a fact that is gone, and its resolution
    /// closes it as deleted. The window is the length of the checks,
    /// Admission and the write.
    ///
    /// @cpt-dod:cpt-cf-construct-dod-review-queue-frozen:p1
    async fn skip_under_review(
        &self,
        construct: &AccessScope,
        plan: &mut Plan,
        owners: &[(NodeKey, NodeKey)],
    ) -> Result<(), DomainError> {
        // @cpt-begin:cpt-cf-construct-algo-review-queue-skip:p1:inst-skip-drop
        let under_review = self
            .ports
            .reviews
            .under_review(
                construct,
                SubjectKey {
                    tenant_id: plan.tenant_id,
                    subject_id: plan.subject_id,
                },
            )
            .await?;
        if under_review.is_empty() {
            return Ok(());
        }
        let planned = plan.steps.len();
        plan.steps.retain(|step| {
            let own = step
                .change
                .touches()
                .is_none_or(|entity| !under_review.contains(entity));
            // A removal takes the nodes the node owns with it, so one that would take a node under review is
            // dropped too.
            let below = match &step.change {
                Change::RemoveEntity { entity } => owned_by(owners, entity)
                    .iter()
                    .any(|owned| under_review.contains(owned)),
                _ => false,
            };
            own && !below
        });
        // Adding a record to a node under review changes it too.
        plan.restated.retain(|key| !under_review.contains(key));
        let dropped = planned - plan.steps.len();
        if dropped > 0 {
            tracing::info!(
                event = "planner_steps_under_review_dropped",
                tenant_id = %plan.tenant_id,
                subject_id = %plan.subject_id,
                dropped,
                "planned steps on facts under review were dropped"
            );
        }
        Ok(())
        // @cpt-end:cpt-cf-construct-algo-review-queue-skip:p1:inst-skip-drop
    }
}

/// Logs a manage-facts call that stored nothing, without what the subject said: the caller's audit event, as a plan
/// without a record has no drop event.
fn nothing_stored(message: &AgentMessage, nothing: NothingStored) -> Managed {
    tracing::info!(
        event = "manage_facts_stored_nothing",
        tenant_id = %message.tenant_id,
        agent = %message.agent,
        reason = nothing.name(),
        "a manage-facts call stored nothing"
    );
    Managed::NothingStored(nothing)
}

/// Whether a chat message is the subject's own. An assistant message states no fact about the subject, so it never
/// reaches the model.
fn from_the_subject(record: &ReceivedRecord) -> bool {
    record.envelope.type_id != CHAT_MESSAGE_TYPE
        || record
            .record
            .pointer("/payload/role")
            .and_then(serde_json::Value::as_str)
            == Some(USER_ROLE)
}

/// Drops every step of a plan of an [`ADDING_TYPES`] record that would remove or replace a value, whatever the record
/// made the model answer.
fn keep_additions(plan: &mut Plan, record: &ReceivedRecord) {
    let planned = plan.steps.len();
    plan.steps
        .retain(|step| step.change.stores_values() && !step.change.replaces());
    let dropped = planned - plan.steps.len();
    if dropped > 0 {
        tracing::warn!(
            event = "planner_removing_steps_dropped",
            tenant_id = %record.tenant_id,
            record_type = %record.envelope.type_id,
            dropped,
            "a plan of a record that only adds removed or replaced a value"
        );
    }
}

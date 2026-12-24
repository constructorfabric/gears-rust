//! Assembles what the gear runs: the processing of received records (planner,
//! checks, Admission, writer) behind a queue, and the profile read.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use futures::FutureExt as _;
use graph_storage_sdk::GraphStorageClientV1;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit_security::{AccessScope, SecurityContext};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::config::{CategoryCheckConfig, ValidConfig};
use crate::domain::admin_facts::{AdminFactsPorts, AdminFactsService};
use crate::domain::admission::{Admission, AdmissionPorts};
use crate::domain::deletion::{Deletion, DeletionPorts, ProfileGenerations, RetentionPeriods};
use crate::domain::erasure::ErasureService;
use crate::domain::error::DomainError;
use crate::domain::model_client::ModelClient;
use crate::domain::one_step::OneStepPath;
use crate::domain::planner::agent::{Planner, PlannerCaps};
use crate::domain::planner::catalog::{Catalog, Catalogs};
use crate::domain::planner::manage::{ManageBudget, ManageFacts};
use crate::domain::planner::processing::{
    PlanWriter, Processing, ProcessingContexts, ProcessingPorts,
};
use crate::domain::profile_read::{CategoryCheck, ProfileReadPorts, ProfileReadService};
use crate::domain::profile_schema::{DefaultSchemas, ProfileSchemas, SchemaEffects};
use crate::domain::profile_writes::{ProfileWrites, WRITE_BUDGET};
use crate::domain::record_forget::RecordForgetService;
use crate::domain::record_intake::{
    DropEvent, DropReason, DropStage, IntakeEvents, RecordHandOff, RecordKey,
};
use crate::domain::review_queue::{ReviewQueueService, ReviewRequests};
use crate::domain::sensitive_data::SensitiveDataChecks;
use crate::domain::subject_control::{SubjectControlPorts, SubjectControlService};
use crate::domain::subject_settings::SubjectSettingsReader;
use crate::domain::tenant_exit::{TenantExit, TenantExitPorts, TenantStatuses};
use crate::infra::admin_facts_events::LogAdminFactsEvents;
use crate::infra::admission_events::LogAdmissionEvents;
use crate::infra::admission_rules::{ConfigAdmissionRules, warn_open_lists};
use crate::infra::deletion_events::LogDeletionEvents;
use crate::infra::deletion_job::DeletionJob;
use crate::infra::intake_events::LogIntakeEvents;
use crate::infra::model::chat_completions::{ChatCompletionsModel, ChatCompletionsSettings};
use crate::infra::panics::panic_message;
use crate::infra::planner_stub::DroppingHandOff;
use crate::infra::processing_contexts::ServiceIdentity;
use crate::infra::processing_metrics::{CountedDrops, ProcessingMetrics, WorkerLoad};
use crate::infra::profile_events::LogProfileEvents;
use crate::infra::record_queue::{RecordQueue, record_queue, serve};
use crate::infra::retention_periods::ConfigRetentionPeriods;
use crate::infra::review_queue_events::LogReviewQueueEvents;
use crate::infra::schema_effects::GraphSchemaEffects;
use crate::infra::storage::deletion_repo::DeletionTables;
use crate::infra::storage::graph::directory::GraphProfileDirectory;
use crate::infra::storage::graph::offboarding::GraphTenantOffboarding;
use crate::infra::storage::graph::reader::GraphProfileSource;
use crate::infra::storage::graph::root::PayloadCounter;
use crate::infra::storage::graph::types::GraphTypes;
use crate::infra::storage::graph::writer::{GraphPlanWriter, SoftDelete, WriterPorts};
use crate::infra::subject_control_events::LogSubjectControlEvents;
use crate::infra::tenant_statuses::HubTenantStatuses;
use construct_sdk::linked_schema::default_schema;

/// [`ProcessingContexts`] for a deployment without a processing identity:
/// Construct has no identity to read or write the profiles as.
struct NoIdentity;

#[async_trait]
impl ProcessingContexts for NoIdentity {
    async fn for_tenant(
        &self,
        _tenant_id: Uuid,
    ) -> Result<(SecurityContext, AccessScope), DomainError> {
        Err(DomainError::NotConfigured(
            "no processing identity is configured".to_owned(),
        ))
    }
}

/// The processing worker the gear starts: the queue it drains and what it
/// runs on each record.
pub struct Worker {
    queue: RecordQueue,
    processing: Arc<Processing>,
    workers: std::num::NonZeroUsize,
    load: WorkerLoad,
    metrics: Arc<ProcessingMetrics>,
    events: Arc<dyn IntakeEvents>,
}

impl Worker {
    /// The records the worker has on hand, for the gear's stop to report.
    #[must_use]
    pub fn load(&self) -> WorkerLoad {
        self.load.clone()
    }

    /// Process queued records until `cancel` fires.
    ///
    /// NOT cancel-safe for the records in flight: when `cancel` fires, or the
    /// gear's stop deadline aborts the task, a record being processed stops
    /// where it is, with no drop event, and a record still queued is lost.
    /// Graph storage is left consistent, because a plan is stored in one
    /// write that lands whole or not at all. A stopped record's identity
    /// stays in intake, so a resend is a repeat, as the DESIGN states.
    ///
    /// A record whose processing panics is dropped with an event and an error
    /// log; the worker goes on with the next.
    pub async fn run(self, cancel: CancellationToken) {
        let (processing, load, metrics, events) =
            (self.processing, self.load, self.metrics, self.events);
        serve(
            self.queue,
            move |record| {
                let processing = Arc::clone(&processing);
                let metrics = Arc::clone(&metrics);
                let events = Arc::clone(&events);
                let in_flight = load.start();
                let span = tracing::info_span!(
                    "construct_process_record",
                    tenant_id = %record.tenant_id,
                    record_type = %record.envelope.type_id,
                    record_key = %RecordKey::of_record(&record),
                    connector = %record.connector,
                    subject_id = record.envelope.subject_id.map(tracing::field::display),
                );
                async move {
                    let started = std::time::Instant::now();
                    let processed = AssertUnwindSafe(processing.process(&record))
                        .catch_unwind()
                        .await;
                    if let Err(panic) = processed {
                        tracing::error!(
                            panic = panic_message(panic.as_ref()),
                            "construct: processing a record panicked; the record is dropped"
                        );
                        events.dropped(DropEvent::for_record(
                            &record,
                            DropStage::Worker,
                            DropReason::ProcessingFailed,
                        ));
                    }
                    metrics.processed(started.elapsed());
                    drop(in_flight);
                }
                .instrument(span)
            },
            self.workers,
            cancel,
        )
        .await;
    }
}

/// What the gear runs.
pub struct Pipeline {
    /// Where intake hands a received record.
    pub hand_off: Arc<dyn RecordHandOff>,
    /// The worker to start, none when processing is not configured.
    pub worker: Option<Worker>,
    pub profile: Arc<ProfileReadService>,
    pub subject_control: Arc<SubjectControlService>,
    pub review_queue: Arc<ReviewQueueService>,
    pub admin_facts: Arc<AdminFactsService>,
    /// Manage-facts, on the worker's processing chain; not configured when processing is not.
    pub manage: Arc<ManageFacts>,
    pub erasure: Arc<ErasureService>,
    /// A connector's forget of the records it sent.
    pub record_forget: Arc<RecordForgetService>,
    /// The cluster leader's deletion job.
    pub deletion_job: Arc<DeletionJob>,
    /// The tenants' retention periods, which intake checks a record against.
    pub retention: Arc<dyn RetentionPeriods>,
    /// The subjects' profile generations, which a record intake takes carries.
    pub generations: Arc<dyn ProfileGenerations>,
    /// What a change of a person's schema does in graph storage: registers the types, forgets removed kinds.
    pub schema_effects: Arc<dyn SchemaEffects>,
}

/// How long manage-facts may take: [`WRITE_BUDGET`] for the steps before the write, as the other write paths have,
/// and 27 seconds for the whole call, the write included, inside the API gateway's 30-second request timeout.
pub(crate) const MANAGE_BUDGET: ManageBudget = ManageBudget {
    before_write: WRITE_BUDGET,
    answer: Duration::from_secs(27),
};

/// Build the pipeline from the config.
///
/// Processing runs when both a processing identity and a model are
/// configured; otherwise intake keeps dropping received records with an
/// event, as before the planner existed, and manage-facts answers not
/// configured. The profile read needs the identity.
///
/// # Errors
///
/// When the configured model or the person types cannot be used, a defect in
/// the config or the gear.
///
/// @cpt-dod:cpt-cf-construct-dod-profile-reader-wiring:p1
#[expect(
    clippy::too_many_arguments,
    reason = "the gear's collaborators, each given once"
)]
pub fn build(
    cfg: &ValidConfig,
    hub: &Arc<ClientHub>,
    graph: Arc<dyn GraphStorageClientV1>,
    settings: Arc<dyn SubjectSettingsReader>,
    reviews: Arc<dyn ReviewRequests>,
    deletion: Arc<DeletionTables>,
    policy_enforcer: PolicyEnforcer,
    schemas: Arc<dyn ProfileSchemas>,
) -> anyhow::Result<Pipeline> {
    let model: Option<Arc<dyn ModelClient>> = match &cfg.config().model {
        Some(model) => Some(Arc::new(ChatCompletionsModel::new(
            Arc::clone(hub),
            ChatCompletionsSettings {
                upstream_alias: model.upstream_alias.clone(),
                model: model.model.clone(),
                timeout: model.timeout,
            },
        )?)),
        None => None,
    };
    assemble_with(
        cfg,
        model,
        graph,
        settings,
        reviews,
        deletion,
        policy_enforcer,
        Arc::new(HubTenantStatuses::new(Arc::clone(hub))),
        schemas,
    )
}

/// [`build`] with the model given, the seam a test uses for a scripted model.
///
/// # Errors
///
/// When the person types cannot be read, a defect in the gear.
#[expect(
    clippy::too_many_arguments,
    reason = "the gear's collaborators, each given once; a test replaces any of them"
)]
pub fn assemble(
    cfg: &ValidConfig,
    model: Option<Arc<dyn ModelClient>>,
    graph: Arc<dyn GraphStorageClientV1>,
    settings: Arc<dyn SubjectSettingsReader>,
    reviews: Arc<dyn ReviewRequests>,
    deletion: Arc<DeletionTables>,
    policy_enforcer: PolicyEnforcer,
    statuses: Arc<dyn TenantStatuses>,
) -> anyhow::Result<Pipeline> {
    assemble_with(
        cfg,
        model,
        graph,
        settings,
        reviews,
        deletion,
        policy_enforcer,
        statuses,
        Arc::new(DefaultSchemas::new()),
    )
}

/// [`assemble`] with where each person's profile schema comes from: the default schema for everyone, or the
/// schemas the hosts set.
///
/// # Errors
///
/// As [`assemble`].
#[expect(
    clippy::too_many_arguments,
    reason = "the gear's collaborators, each given once; a test replaces any of them"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the gear's wiring, one block after another"
)]
pub fn assemble_with(
    cfg: &ValidConfig,
    model: Option<Arc<dyn ModelClient>>,
    graph: Arc<dyn GraphStorageClientV1>,
    settings: Arc<dyn SubjectSettingsReader>,
    reviews: Arc<dyn ReviewRequests>,
    deletion: Arc<DeletionTables>,
    policy_enforcer: PolicyEnforcer,
    statuses: Arc<dyn TenantStatuses>,
    schemas: Arc<dyn ProfileSchemas>,
) -> anyhow::Result<Pipeline> {
    let configured = Configured::of(cfg, model.as_ref());
    let identity = cfg
        .identity()
        .map(|identity| ServiceIdentity::new(identity.id));
    let contexts: Arc<dyn ProcessingContexts> = match identity {
        Some(identity) => Arc::new(identity),
        None => Arc::new(NoIdentity),
    };

    // @cpt-begin:cpt-cf-construct-algo-profile-reader-wire:p1:inst-wire-read
    // Without an identity the read answers not configured at the identity, before
    // it reaches graph storage.
    let periods = Arc::new(ConfigRetentionPeriods::new(cfg.config().retention.clone()));
    // @cpt-begin:cpt-cf-construct-algo-erasure-wire:p1:inst-wire-generations
    // The reader and the writer find a profile's root in the generation the
    // settings table keeps, which an erasure moves on. The planner reads no
    // fact past the tenant's retention period.
    let reader = Arc::new(
        GraphProfileSource::new(
            Arc::clone(&graph),
            Arc::new(PayloadCounter),
            Arc::clone(&deletion) as _,
            Arc::clone(&periods) as _,
        )
        .with_schemas(Arc::clone(&schemas)),
    );
    // @cpt-end:cpt-cf-construct-algo-erasure-wire:p1:inst-wire-generations
    let profile = Arc::new(
        ProfileReadService::new(
            ProfileReadPorts {
                settings: Arc::clone(&settings),
                profiles: Arc::clone(&reader) as _,
                contexts: Arc::clone(&contexts),
                events: Arc::new(LogProfileEvents),
                reviews: Arc::clone(&reviews) as _,
                retention: Arc::clone(&periods) as _,
            },
            policy_enforcer.clone(),
            // Without an identity the read answers not configured before it
            // checks a category, so the check it would take does not matter.
            match cfg.identity().map(|identity| identity.category_check) {
                Some(CategoryCheckConfig::OneCall) => CategoryCheck::OneCall,
                Some(CategoryCheckConfig::PerCategory) | None => CategoryCheck::PerCategory,
            },
        )
        .with_schemas(Arc::clone(&schemas)),
    );
    // @cpt-end:cpt-cf-construct-algo-profile-reader-wire:p1:inst-wire-read

    // @cpt-begin:cpt-cf-construct-algo-subject-control-wire:p1:inst-wire-subject-control
    // The writer stores processing's plans and the subject's deletes, so a
    // subject deletes its facts also where no model is configured.
    let types = Arc::new(GraphTypes::new(Arc::clone(&graph)));
    let graph_writer = Arc::new(
        GraphPlanWriter::new(WriterPorts {
            client: Arc::clone(&graph),
            types: Arc::clone(&types),
            version: Arc::new(PayloadCounter),
            removal: Arc::new(SoftDelete::new(Arc::clone(&graph))),
            generations: Arc::clone(&deletion) as _,
            tenants: Arc::clone(&deletion) as _,
        })
        .with_schemas(Arc::clone(&schemas)),
    );
    let writer: Arc<dyn PlanWriter> = Arc::clone(&graph_writer) as _;
    let profile_writes = Arc::new(ProfileWrites::new(
        Arc::clone(&reader) as _,
        Arc::clone(&writer),
        Arc::clone(&contexts),
        cfg.config().processing.max_reruns,
    ));
    let schema_effects: Arc<dyn SchemaEffects> = Arc::new(GraphSchemaEffects::new(
        types,
        Arc::clone(&profile_writes),
        Arc::clone(&reviews),
        Arc::new(LogReviewQueueEvents),
    ));
    let subject_control = Arc::new(SubjectControlService::new(
        SubjectControlPorts {
            writes: Arc::clone(&profile_writes),
            settings: Arc::clone(&settings),
            events: Arc::new(LogSubjectControlEvents),
            reviews: Arc::clone(&reviews),
            review_events: Arc::new(LogReviewQueueEvents),
        },
        policy_enforcer.clone(),
    ));
    // @cpt-end:cpt-cf-construct-algo-subject-control-wire:p1:inst-wire-subject-control

    // @cpt-begin:cpt-cf-construct-algo-review-queue-wire:p1:inst-wire-review-queue
    // A correction stores a value, so it runs only where record processing
    // may: with an identity and the opt-in to store values unchecked. A
    // rejection and a delete need neither.
    let catalogs = Arc::new(Catalogs::new(schemas));
    let stores_unchecked = identity.is_some() && configured.unchecked.present();
    if stores_unchecked {
        warn_unchecked(cfg);
    }
    let one_step = stores_unchecked.then(|| {
        let (checks, admission) =
            value_stages(cfg, Arc::clone(&settings), Arc::new(LogIntakeEvents));
        Arc::new(OneStepPath {
            checks,
            admission,
            catalogs: Arc::clone(&catalogs),
        })
    });
    let review_queue = Arc::new(ReviewQueueService::new(
        Arc::clone(&profile_writes),
        Arc::clone(&reviews),
        Arc::new(LogReviewQueueEvents),
        one_step.clone(),
        policy_enforcer.clone(),
    ));
    // @cpt-end:cpt-cf-construct-algo-review-queue-wire:p1:inst-wire-review-queue

    // @cpt-begin:cpt-cf-construct-algo-admin-facts-wire:p2:inst-wire-admin-facts
    // An administrator's add and edit store values through the same path as
    // a correction, under the same opt-in; a read and a delete need neither.
    let admin_facts = Arc::new(AdminFactsService::new(
        AdminFactsPorts {
            writes: Arc::clone(&profile_writes),
            review_queue: Arc::clone(&review_queue),
            one_step,
            events: Arc::new(LogAdminFactsEvents),
        },
        policy_enforcer.clone(),
    ));
    // @cpt-end:cpt-cf-construct-algo-admin-facts-wire:p2:inst-wire-admin-facts

    let deletion_events = Arc::new(LogDeletionEvents);
    let record_forget = Arc::new(RecordForgetService::new(
        Arc::clone(&profile_writes),
        Arc::clone(&reviews) as _,
        Arc::clone(&deletion) as _,
        Arc::clone(&deletion_events) as _,
        policy_enforcer.clone(),
    ));

    // @cpt-begin:cpt-cf-construct-algo-erasure-wire:p1:inst-wire-deletion
    // Erasure and retention run as Construct, so without a processing
    // identity an erasure is marked, serves nothing, and stays marked until
    // one is configured.
    // @cpt-begin:cpt-cf-construct-algo-retention-tenant-exit:p2:inst-exit-wire
    // A deleted tenant's exit runs as Construct too, and asks the tenant
    // resolver and graph storage's offboarding.
    let exit = Arc::new(TenantExit::new(TenantExitPorts {
        contexts: Arc::clone(&contexts),
        statuses,
        graph: Arc::new(GraphTenantOffboarding::new(Arc::clone(&graph))),
        tables: Arc::clone(&deletion) as _,
        events: Arc::clone(&deletion_events) as _,
    }));
    // @cpt-end:cpt-cf-construct-algo-retention-tenant-exit:p2:inst-exit-wire
    let runner = Arc::new(Deletion::new(DeletionPorts {
        writes: profile_writes,
        roots: graph_writer,
        directory: Arc::new(GraphProfileDirectory::new(graph)),
        store: Arc::clone(&deletion) as _,
        reviews: Arc::clone(&reviews),
        review_events: Arc::new(LogReviewQueueEvents),
        events: Arc::clone(&deletion_events) as _,
    }));
    let erasure = Arc::new(ErasureService::new(
        Arc::clone(&deletion) as _,
        deletion_events,
        policy_enforcer.clone(),
    ));
    let deletion_job = Arc::new(DeletionJob::new(
        runner,
        Arc::clone(&deletion) as _,
        Arc::clone(&periods) as _,
        exit,
        &cfg.config().deletion,
    ));
    // @cpt-end:cpt-cf-construct-algo-erasure-wire:p1:inst-wire-deletion

    // @cpt-begin:cpt-cf-construct-algo-profile-reader-wire:p1:inst-wire-processing
    // No real sensitive-data check exists yet, so processing runs only where
    // the deployment opted in to storing values unchecked.
    let (true, true, Some(model)) = (identity.is_some(), configured.unchecked.present(), model)
    else {
        configured.log();
        return Ok(Pipeline {
            hand_off: Arc::new(DroppingHandOff::new(Arc::new(LogIntakeEvents))),
            worker: None,
            profile,
            subject_control,
            review_queue,
            admin_facts,
            manage: Arc::new(ManageFacts::not_configured(
                contexts,
                policy_enforcer,
                MANAGE_BUDGET,
            )),
            erasure,
            record_forget,
            deletion_job,
            retention: periods,
            generations: deletion,
            schema_effects,
        });
    };
    let (hand_off, queue) = record_queue(cfg.config().processing.queue_capacity);
    let hand_off = Arc::new(hand_off);
    let load = WorkerLoad::new(Arc::downgrade(&hand_off));
    let metrics = Arc::new(ProcessingMetrics::new(
        &load,
        &opentelemetry::global::meter("construct"),
    ));
    let events: Arc<dyn IntakeEvents> = Arc::new(CountedDrops::new(
        Arc::new(LogIntakeEvents),
        Arc::clone(&metrics),
    ));
    let planner = Planner::new(
        model,
        Arc::new(Catalog::load(&default_schema()).context("the person types' property catalog")?),
        Arc::clone(&events) as _,
        PlannerCaps {
            max_rounds: cfg.config().processing.max_rounds,
            max_tokens: cfg.config().processing.max_tokens,
        },
    )
    .with_catalogs(Arc::clone(&catalogs));
    let (checks, admission) = value_stages(cfg, settings, Arc::clone(&events) as _);
    let processing = Arc::new(
        Processing::new(
            planner,
            checks,
            admission,
            ProcessingPorts {
                contexts: Arc::clone(&contexts),
                profiles: reader,
                writer,
                events: Arc::clone(&events),
                reviews: reviews as _,
                generations: Arc::clone(&deletion) as _,
            },
            cfg.config().processing.max_reruns,
        )
        .with_promotion(cfg.config().processing.promotion_signals),
    );
    // @cpt-begin:cpt-cf-construct-algo-profile-reader-wire:p1:inst-wire-manage
    let manage = Arc::new(ManageFacts::new(
        Arc::clone(&processing),
        contexts,
        policy_enforcer,
        MANAGE_BUDGET,
    ));
    // @cpt-end:cpt-cf-construct-algo-profile-reader-wire:p1:inst-wire-manage
    Ok(Pipeline {
        hand_off,
        worker: Some(Worker {
            queue,
            processing,
            workers: cfg.config().processing.workers,
            load,
            metrics,
            events,
        }),
        profile,
        subject_control,
        review_queue,
        admin_facts,
        manage,
        erasure,
        record_forget,
        deletion_job,
        retention: periods,
        generations: deletion,
        schema_effects,
    })
    // @cpt-end:cpt-cf-construct-algo-profile-reader-wire:p1:inst-wire-processing
}

/// The stages every value Construct stores passes before the writer: the
/// sensitive-data checks and Admission. Record processing and a reviewer's
/// correction both take theirs from here, so a check added here guards both.
fn value_stages(
    cfg: &ValidConfig,
    settings: Arc<dyn SubjectSettingsReader>,
    drops: Arc<dyn IntakeEvents>,
) -> (SensitiveDataChecks, Admission) {
    // Every value is allowed until a real check exists; the deployment opted
    // in, and the operator is told so at start-up.
    let checks = SensitiveDataChecks::new(Vec::new(), Arc::clone(&drops));
    let admission = Admission::new(AdmissionPorts {
        settings,
        rules: Arc::new(ConfigAdmissionRules::new(&cfg.config().admission)),
        events: Arc::new(LogAdmissionEvents),
        drops,
    });
    (checks, admission)
}

/// Tell the operator at start-up that values are stored without a
/// sensitive-data check, by record processing where it runs and by
/// reviewers' corrections.
fn warn_unchecked(cfg: &ValidConfig) {
    tracing::warn!(
        "construct: no sensitive-data check exists; every value that Admission lets through is \
         stored, from records and from reviewers' corrections"
    );
    warn_open_lists(&cfg.config().admission);
}

/// Whether the deployment has one of the processing's prerequisites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Present,
    Missing,
}

impl Part {
    fn of<T>(value: Option<&T>) -> Self {
        if value.is_some() {
            Self::Present
        } else {
            Self::Missing
        }
    }

    fn present(self) -> bool {
        self == Self::Present
    }
}

/// Which of the processing's prerequisites the deployment has.
#[derive(Debug, Clone, Copy)]
struct Configured {
    identity: Part,
    model: Part,
    /// The opt-in to process without sensitive-data checks.
    unchecked: Part,
}

impl Configured {
    /// Which of processing's prerequisites `cfg` and `model` give.
    fn of(cfg: &ValidConfig, model: Option<&Arc<dyn ModelClient>>) -> Self {
        Self {
            identity: Part::of(cfg.identity().as_ref()),
            model: Part::of(model),
            unchecked: if cfg.config().processing.run_without_sensitive_data_checks {
                Part::Present
            } else {
                Part::Missing
            },
        }
    }

    /// Say at start-up what is not configured: an info line when processing
    /// is off on purpose (neither identity nor model), a warning when it is
    /// only partly configured or lacks the opt-in to run without
    /// sensitive-data checks, each naming manage-facts as not configured too,
    /// and a warning when the profile read is not configured.
    #[expect(
        clippy::cognitive_complexity,
        reason = "three log lines; the tracing macros count toward the complexity"
    )]
    fn log(self) {
        let (identity, model) = (self.identity.present(), self.model.present());
        if !identity && !model {
            tracing::info!(
                "construct: record processing is not configured; received records are dropped \
                 and manage-facts answers 501"
            );
        } else if identity && model {
            tracing::warn!(
                "construct: record processing needs processing.run_without_sensitive_data_checks \
                 while no sensitive-data check exists; received records are dropped and manage-facts \
                 answers 501"
            );
        } else {
            tracing::warn!(
                processing_identity = identity,
                model = model,
                "construct: record processing is only partly configured; received records are \
                 dropped and manage-facts answers 501"
            );
        }
        if !identity {
            tracing::warn!(
                "construct: the profile read answers 501, not configured, until processing_identity is set"
            );
            tracing::warn!(
                "construct: an erasure is marked, and serves nothing, but is not run, and \
                 retention removes nothing, until processing_identity is set"
            );
        }
    }
}

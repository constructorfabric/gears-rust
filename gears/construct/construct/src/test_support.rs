//! Test helpers shared by the service and repository tests: an in-memory
//! database with the gear's migrations, a security context, and stub policy
//! services.

use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::{
    AuthZResolverApi, PolicyEnforcer,
    constraints::{Constraint, InPredicate, Predicate},
    models::{EvaluationRequest, EvaluationResponse, EvaluationResponseContext},
};
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::ScopeError;
use toolkit_db::{ConnectOpts, Db, connect_db, legacy::DBProvider};
use toolkit_security::{AccessScope, PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

use crate::api::rest::types::ConcreteIntake;
use crate::domain::admission::{
    Admission, AdmissionEvents, AdmissionPorts, AdmissionRules, AdmissionRulesSource, Allowed,
    SensitiveDataEvent,
};
use crate::domain::error::DomainError;
use crate::domain::plan::{Change, Forgetting, NodeKey, Origin, Plan, PlanValue, Property, Step};
use crate::domain::profile_read::SourceRecord;
use crate::domain::profile_writes::ProfileWrites;
use crate::domain::record_forget::{
    Forgotten, ForgottenRecord, RecordForgetService, RecordIdRemoval,
};
use crate::domain::record_intake::{
    DropEvent, Envelope, IntakeEvents, IntakePorts, ReceivedRecord, RecordHandOff,
    RecordIntakeService, RecordKey, RecordTypes,
};
use crate::domain::sensitive_data::{Found, SensitiveDataCheck, SensitiveDataKind, Verdict};
use crate::domain::subject_settings::{
    SettingsLookup, SubjectKey, SubjectSettings, SubjectSettingsReader, SubjectSettingsService,
    TenantDefaults,
};
use crate::infra::connector_switch::ConfigConnectorSwitch;
use crate::infra::record_types::RegistryRecordTypes;
use crate::infra::storage::migrations::Migrator;
use crate::infra::storage::subject_settings_entity;
use crate::infra::storage::subject_settings_repo::SeaOrmSubjectSettingsRepository;

/// Allows every request and constrains the answer to the subject's tenant and,
/// when the request names one, the resource id (like a real PDP).
pub struct AllowResolver;

#[async_trait]
impl AuthZResolverApi for AllowResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let root_id = request
            .context
            .tenant_context
            .as_ref()
            .and_then(|tc| tc.root_id)
            .or_else(|| {
                request
                    .subject
                    .properties
                    .get("tenant_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .ok_or_else(|| {
                CanonicalError::internal("tenant context is required".to_owned()).create()
            })?;

        let mut predicates = vec![Predicate::In(InPredicate::new(
            pep_properties::OWNER_TENANT_ID,
            [root_id],
        ))];
        if let Some(resource_id) = request.resource.id {
            predicates.push(Predicate::In(InPredicate::new(
                pep_properties::RESOURCE_ID,
                [resource_id],
            )));
        }

        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint { predicates }],
                ..Default::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Allows every request like [`AllowResolver`] and adds an owner constraint for
/// the caller, as a policy that says "owner only" would.
pub struct OwnerOnlyResolver;

#[async_trait]
impl AuthZResolverApi for OwnerOnlyResolver {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let caller = request.subject.id;
        let mut response = AllowResolver.evaluate(ctx, request).await?;
        for constraint in &mut response.context.constraints {
            constraint.predicates.push(Predicate::In(InPredicate::new(
                pep_properties::OWNER_ID,
                [caller],
            )));
        }
        Ok(response)
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Denies every request: a subject without permission.
pub struct DenyResolver;

#[async_trait]
impl AuthZResolverApi for DenyResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: false,
            context: EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Answers as [`AllowResolver`] once `delay` has passed: a stalled policy
/// service.
pub struct SlowResolver(pub std::time::Duration);

#[async_trait]
impl AuthZResolverApi for SlowResolver {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        tokio::time::sleep(self.0).await;
        AllowResolver.evaluate(ctx, request).await
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

pub async fn inmem_db() -> Db {
    use sea_orm_migration::MigratorTrait;

    let opts = ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite::memory:", opts)
        .await
        .expect("connect in-memory database");
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .expect("run migrations");
    db
}

pub fn context_in(tenant_id: Uuid) -> SecurityContext {
    context_of(Uuid::new_v4(), tenant_id)
}

/// The security context of one subject in one tenant.
pub fn context_of(subject_id: Uuid, tenant_id: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(subject_id)
        .subject_tenant_id(tenant_id)
        .build()
        .unwrap()
}

/// The same personalization default for every tenant.
pub struct FixedDefaults(pub bool);

#[async_trait]
impl TenantDefaults for FixedDefaults {
    async fn personalization_default(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
    ) -> Result<bool, DomainError> {
        Ok(self.0)
    }
}

/// The tenant's personalization default, read after `.1`.
pub struct DelayedDefaults(pub bool, pub std::time::Duration);

#[async_trait]
impl TenantDefaults for DelayedDefaults {
    async fn personalization_default(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
    ) -> Result<bool, DomainError> {
        if !self.1.is_zero() {
            tokio::time::sleep(self.1).await;
        }
        Ok(self.0)
    }
}

/// A subject settings service on `db`, with `resolver` as the policy service
/// and `personalization_default` as every tenant's default.
pub fn settings_service(
    db: &Db,
    resolver: Arc<dyn AuthZResolverApi>,
    personalization_default: bool,
) -> SubjectSettingsService<SeaOrmSubjectSettingsRepository> {
    SubjectSettingsService::new(
        Arc::new(DBProvider::new(db.clone())),
        Arc::new(SeaOrmSubjectSettingsRepository::new()),
        Arc::new(FixedDefaults(personalization_default)),
        PolicyEnforcer::new(resolver),
    )
}

/// Construct's own tables as erasure and retention change them.
pub fn deletion_tables(db: &Db) -> Arc<crate::infra::storage::deletion_repo::DeletionTables> {
    Arc::new(crate::infra::storage::deletion_repo::DeletionTables::new(
        Arc::new(DBProvider::new(db.clone())),
    ))
}

/// Stores one subject's settings row, through the secure ORM with a scope for
/// the key's tenant. `None` for the erasure flag leaves the column
/// out of the insert, so the table default applies. The insert's error is
/// returned, not unwrapped, so a test can expect a refusal.
pub async fn insert_subject_settings(
    db: &Db,
    key: SubjectKey,
    personalization_enabled: bool,
    erasure_in_progress: Option<bool>,
) -> Result<(), ScopeError> {
    use sea_orm::{ActiveValue, EntityTrait};
    use toolkit_db::secure::SecureInsertExt;

    let row = subject_settings_entity::ActiveModel {
        tenant_id: ActiveValue::Set(key.tenant_id),
        subject_id: ActiveValue::Set(key.subject_id),
        personalization_enabled: ActiveValue::Set(personalization_enabled),
        erasure_in_progress: erasure_in_progress.map_or(ActiveValue::NotSet, ActiveValue::Set),
        profile_generation: ActiveValue::NotSet,
        erasure_marked_at: ActiveValue::NotSet,
        erasure_attempted_at: ActiveValue::NotSet,
    };
    let conn = db.conn().expect("connection");
    subject_settings_entity::Entity::insert(row.clone())
        .secure()
        .scope_with_model(&AccessScope::for_tenant(key.tenant_id), &row)?
        .exec(&conn)
        .await?;
    Ok(())
}

/// Stores one subject's settings, both columns set.
pub async fn seed_subject_settings(db: &Db, key: SubjectKey, settings: SubjectSettings) {
    insert_subject_settings(
        db,
        key,
        settings.personalization_enabled,
        Some(settings.erasure_in_progress),
    )
    .await
    .expect("insert subject settings");
}

/// A lookup read as "the stored row, or none": for tests whose scope covers
/// the key, so the lookup is `Stored` or `Absent`.
pub trait CoveredLookup {
    fn stored(self) -> Option<SubjectSettings>;
}

impl CoveredLookup for SettingsLookup {
    fn stored(self) -> Option<SubjectSettings> {
        match self {
            Self::Stored(settings) => Some(settings),
            Self::Absent => None,
            Self::OutOfScope(refusal) => {
                panic!("the scope should cover the key, got {refusal:?}")
            }
        }
    }
}

/// One request to the policy service: resource type, action, the context
/// tenant and the tenant named as the owner of the resource.
pub type AskedOfPolicyService = (String, String, Option<Uuid>, Option<String>);

/// Records what is asked of the policy service, then allows it like
/// [`AllowResolver`].
#[derive(Default)]
pub struct RecordingResolver {
    pub asked: std::sync::Mutex<Vec<AskedOfPolicyService>>,
}

#[async_trait]
impl AuthZResolverApi for RecordingResolver {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.asked.lock().unwrap().push((
            request.resource.resource_type.clone(),
            request.action.name.clone(),
            request
                .context
                .tenant_context
                .as_ref()
                .and_then(|tc| tc.root_id),
            request
                .resource
                .properties
                .get(pep_properties::OWNER_TENANT_ID)
                .and_then(|v| v.as_str())
                .map(str::to_owned),
        ));
        AllowResolver.evaluate(ctx, request).await
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Allows every request but constrains it to the caller's own tenant,
/// ignoring the tenant the request names: a connector the platform does not
/// authorize for another tenant.
pub struct OwnTenantOnlyResolver;

#[async_trait]
impl AuthZResolverApi for OwnTenantOnlyResolver {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        mut request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        request.context.tenant_context = None;
        AllowResolver.evaluate(ctx, request).await
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A chat message record, valid for its type, about `subject_id`.
pub fn chat_record(subject_id: Uuid, provenance: &str, version: &str) -> serde_json::Value {
    serde_json::json!({
        "type": construct_sdk::gts::CHAT_MESSAGE_TYPE,
        "provenance": provenance,
        "version": version,
        "observed_at": "2026-09-10T09:13:05Z",
        "subject_id": subject_id.to_string(),
        "payload": {
            "source": "chat_engine",
            "message_id": "msg-7",
            "thread_id": "thread-42",
            "role": "user",
            "text": "Which of these two papers contradict each other?"
        }
    })
}

/// A received chat message for `subject_id` in `tenant_id`, as intake hands it on.
pub fn received_chat_record(tenant_id: Uuid, subject_id: Uuid) -> ReceivedRecord {
    let provenance = "chat_engine/thread-42/msg-7";
    ReceivedRecord {
        tenant_id,
        connector: "chat_engine".to_owned(),
        envelope: Envelope {
            type_id: construct_sdk::gts::CHAT_MESSAGE_TYPE.to_owned(),
            provenance: provenance.to_owned(),
            version: "v1".to_owned(),
            subject_id: Some(subject_id),
            observed_at: time::OffsetDateTime::UNIX_EPOCH,
        },
        record: chat_record(subject_id, provenance, "v1"),
        generation: 0,
    }
}

/// One valid record of each derived type.
pub fn example_records() -> Vec<serde_json::Value> {
    let subject = "5d1f2c3a-8b4e-4c6d-9a1b-2c3d4e5f6a7b";
    vec![
        chat_record(
            Uuid::parse_str(subject).expect("uuid"),
            "chat_engine/thread-42/msg-7",
            "2026-09-10T09:13:00Z",
        ),
        serde_json::json!({
            "type": construct_sdk::gts::ENRICHMENT_FACT_CANDIDATE_TYPE,
            "provenance": "sha256:274b22ce748a45969ec5ead82845fc9324ffa01755758d9f2ab44c98f690fc15",
            "version": "sha256:f0606b676be2895716327ce8c55faa64bfbcd9e6231d2a25f081e6e8bb716e79",
            "observed_at": "2026-09-10T07:30:00Z",
            "subject_id": subject,
            "payload": {
                "field": "board",
                "value": "Jane Doe serves on the scientific advisory board of the Swiss Institute of Bioinformatics.",
                "evidence": "Jane Doe joined the institute's scientific advisory board in 2024.",
                "source_url": "https://example.org/news/sib-advisory-board",
                "confidence": 0.83,
                "trust_tier": "found",
                "identity_confidence": 0.91
            }
        }),
        serde_json::json!({
            "type": construct_sdk::gts::MASTERY_COURSE_CATALOG_TYPE,
            "provenance": "lms-eu/course-101",
            "version": "2026-09-01T12:00:00Z",
            "observed_at": "2026-09-10T08:05:00Z",
            "payload": {
                "course_id": "course-101",
                "title": "Introduction to Computational Biology",
                "sections": [{ "section_index": 0, "title": "Sequence alignment" }],
                "concepts": [
                    { "concept_index": 0, "name": "Dynamic programming", "section_index": 0 },
                    { "concept_index": 1, "name": "Substitution matrices", "section_index": 0 }
                ]
            }
        }),
        serde_json::json!({
            "type": construct_sdk::gts::MASTERY_STUDENT_MASTERY_TYPE,
            "provenance": "lms-eu/course-101/student-5d1f2c3a-8b4e-4c6d-9a1b-2c3d4e5f6a7b",
            "version": "2026-09-10T08:00:00Z",
            "observed_at": "2026-09-10T08:05:00Z",
            "subject_id": subject,
            "payload": {
                "course_id": "course-101",
                "model_name": "bkt",
                "model_version": 3,
                "concepts": [
                    { "concept_index": 0, "score": 0.81, "signal_count": 12 },
                    { "concept_index": 1, "score": 0.35, "signal_count": 4 }
                ]
            }
        }),
        serde_json::json!({
            "type": construct_sdk::gts::SCREEN_TEXT_TYPE,
            "provenance": format!("{subject}/screen/8f2c41d0/sha256:58f368ea7dc714e7b191ca99d9a60e0a037fa8dc7a5b64916fead853cbf29c6f"),
            "version": "sha256:58f368ea7dc714e7b191ca99d9a60e0a037fa8dc7a5b64916fead853cbf29c6f",
            "observed_at": "2026-09-10T09:20:05Z",
            "subject_id": subject,
            "payload": {
                "application": "Slack",
                "title": "Priya Shah (DM)",
                "text": "Priya Shah: Dana, could you review the onboarding script by Friday?"
            }
        }),
    ]
}

/// A mock types registry holding every Type Schema and Instance of this
/// binary's GTS inventory, which includes the SDK's record types.
pub fn record_types_registry() -> Arc<types_registry_sdk::testing_platform::MockTypesRegistry> {
    let registry = Arc::new(types_registry_sdk::testing_platform::MockTypesRegistry::new());
    registry.seed_inventory();
    registry
}

/// A `ClientHub` with a types registry that knows the SDK's record types.
pub fn hub_with_record_types() -> Arc<toolkit::client_hub::ClientHub> {
    let hub = Arc::new(toolkit::client_hub::ClientHub::new());
    record_types_registry().install(&hub);
    hub
}

/// Keeps every record handed off, so a test can see what was received.
#[derive(Default)]
pub struct RecordingHandOff {
    pub received: std::sync::Mutex<Vec<ReceivedRecord>>,
}

impl RecordHandOff for RecordingHandOff {
    fn hand_off(&self, record: ReceivedRecord) -> Result<(), DomainError> {
        self.received.lock().unwrap().push(record);
        Ok(())
    }
}

/// Keeps every drop event, so a test can see what was dropped.
#[derive(Default)]
pub struct RecordingEvents {
    pub dropped: std::sync::Mutex<Vec<DropEvent>>,
}

impl RecordingEvents {
    pub fn taken(&self) -> Vec<DropEvent> {
        self.dropped.lock().unwrap().clone()
    }
}

impl IntakeEvents for RecordingEvents {
    fn dropped(&self, event: DropEvent) {
        self.dropped.lock().unwrap().push(event);
    }
}

/// The policy service answers with an error instead of a decision.
pub struct ErroringResolver(pub fn() -> CanonicalError);

#[async_trait]
impl AuthZResolverApi for ErroringResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Err((self.0)())
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// The policy service never answers.
pub struct PendingResolver;

#[async_trait]
impl AuthZResolverApi for PendingResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        std::future::pending().await
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// What a test intake is built from. The defaults take every record a valid
/// connector sends: the SDK's record types, every connector on, and
/// personalization on for new subjects.
pub struct IntakeFixture {
    pub resolver: Arc<dyn AuthZResolverApi>,
    pub types: Arc<dyn RecordTypes>,
    pub connectors_off: Vec<Uuid>,
    pub personalization_default: bool,
    pub hand_off: Arc<RecordingHandOff>,
    /// Wire the production stub, which drops every record with a drop event,
    /// instead of the recording hand-off. The events go to `events`.
    pub dropping: bool,
    pub events: Arc<RecordingEvents>,
    /// A deadline for the policy service, shorter than the enforcer's default.
    pub policy_deadline: Option<std::time::Duration>,
    /// Hand received records here instead, such as the processing queue.
    pub hand_off_to: Option<Arc<dyn RecordHandOff>>,
    /// How long the tenant's default takes to read, inside the receive
    /// window.
    pub tenant_default_delay: std::time::Duration,
    /// The tenants' retention periods; none by default.
    pub retention: crate::config::RetentionConfig,
    /// The subjects' profile generations; 0 by default.
    pub generations: Arc<SharedGeneration>,
    /// Read the generations here instead, such as the pipeline's store.
    pub generations_from: Option<Arc<dyn crate::domain::deletion::ProfileGenerations>>,
}

impl Default for IntakeFixture {
    fn default() -> Self {
        Self {
            resolver: Arc::new(AllowResolver),
            types: Arc::new(
                RegistryRecordTypes::new(hub_with_record_types()).expect("record types"),
            ),
            connectors_off: Vec::new(),
            personalization_default: true,
            hand_off: Arc::new(RecordingHandOff::default()),
            dropping: false,
            events: Arc::new(RecordingEvents::default()),
            policy_deadline: None,
            hand_off_to: None,
            tenant_default_delay: std::time::Duration::ZERO,
            retention: crate::config::RetentionConfig::default(),
            generations: Arc::default(),
            generations_from: None,
        }
    }
}

impl IntakeFixture {
    pub fn build(&self, db: &Db) -> ConcreteIntake {
        use crate::domain::subject_settings::SubjectSettingsService;
        use crate::infra::storage::record_ids_repo::SeaOrmRecordIdRepository;
        use crate::infra::storage::subject_settings_repo::SeaOrmSubjectSettingsRepository;

        let db = Arc::new(toolkit_db::legacy::DBProvider::new(db.clone()));
        let mut enforcer = PolicyEnforcer::new(Arc::clone(&self.resolver));
        if let Some(deadline) = self.policy_deadline {
            enforcer = enforcer.with_deadline(deadline);
        }
        let hand_off: Arc<dyn RecordHandOff> = if let Some(hand_off) = &self.hand_off_to {
            Arc::clone(hand_off)
        } else if self.dropping {
            Arc::new(crate::infra::planner_stub::DroppingHandOff::new(
                Arc::clone(&self.events) as Arc<dyn IntakeEvents>,
            ))
        } else {
            Arc::clone(&self.hand_off) as Arc<dyn RecordHandOff>
        };
        let settings = Arc::new(SubjectSettingsService::new(
            Arc::clone(&db),
            Arc::new(SeaOrmSubjectSettingsRepository::new()),
            Arc::new(DelayedDefaults(
                self.personalization_default,
                self.tenant_default_delay,
            )),
            enforcer.clone(),
        ));
        RecordIntakeService::new(
            db,
            Arc::new(SeaOrmRecordIdRepository::new()),
            settings,
            IntakePorts {
                types: Arc::clone(&self.types),
                switch: Arc::new(ConfigConnectorSwitch::new(self.connectors_off.clone())),
                hand_off,
                retention: Arc::new(
                    crate::infra::retention_periods::ConfigRetentionPeriods::new(
                        self.retention.clone(),
                    ),
                ),
                generations: self
                    .generations_from
                    .clone()
                    .unwrap_or_else(|| Arc::clone(&self.generations) as _),
            },
            enforcer,
        )
    }

    pub fn received(&self) -> Vec<ReceivedRecord> {
        self.hand_off.received.lock().unwrap().clone()
    }
}

/// How many record identities are stored, in every tenant.
pub async fn stored_record_ids(db: &Db) -> usize {
    use sea_orm::EntityTrait;
    use toolkit_db::secure::SecureEntityExt;

    let conn = db.conn().expect("connection");
    crate::infra::storage::record_ids_entity::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .all(&conn)
        .await
        .expect("list record ids")
        .len()
}

// --- Plans, checks and Admission ---

/// A plan from a connector's record for a new subject, with the given steps.
pub fn connector_plan(steps: Vec<Step>) -> Plan {
    Plan {
        tenant_id: Uuid::new_v4(),
        subject_id: Uuid::new_v4(),
        origin: Origin::Connector {
            connector: "connector-a".to_owned(),
            provenance: "chat_engine/thread-42/msg-7".to_owned(),
            version: "v1".to_owned(),
            type_id: construct_sdk::gts::CHAT_MESSAGE_TYPE.to_owned(),
            observed_at: time::OffsetDateTime::UNIX_EPOCH,
        },
        restated: Vec::new(),
        forgetting: Forgetting::default(),
        profile_version: Some(3),
        steps,
        candidates: None,
    }
}

/// The same plan, written by a person with `origin`: no step has a confidence.
pub fn by_a_person(mut plan: Plan, origin: Origin) -> Plan {
    plan.origin = origin;
    for step in &mut plan.steps {
        step.confidence = None;
    }
    plan
}

/// A model's step that adds an entity of `kind` with `properties`.
pub fn add_entity(kind: &str, properties: &[(&str, &str)]) -> Step {
    Step {
        entity_kind: kind.to_owned(),
        change: Change::AddEntity {
            key: NodeKey(Uuid::new_v4().to_string()),
            owner: None,
            properties: properties
                .iter()
                .map(|(name, value)| Property::new(*name, *value))
                .collect(),
        },
        confidence: Some(0.9),
    }
}

/// A model's step that adds an entity of `kind` with one property whose value
/// is `value`, such as an object of fields.
pub fn add_value(kind: &str, name: &str, value: serde_json::Value) -> Step {
    Step {
        entity_kind: kind.to_owned(),
        change: Change::AddEntity {
            key: NodeKey(Uuid::new_v4().to_string()),
            owner: None,
            properties: vec![Property::new(name, value)],
        },
        confidence: Some(0.9),
    }
}

/// A model's step that gives an existing property of `kind` a new value.
pub fn replace_property(kind: &str, name: &str, value: &str) -> Step {
    Step {
        entity_kind: kind.to_owned(),
        change: Change::ReplaceProperty {
            entity: NodeKey("entity-1".to_owned()),
            property: Property::new(name, value),
        },
        confidence: Some(0.9),
    }
}

/// A model's step that removes an entity of `kind`.
pub fn remove_entity(kind: &str) -> Step {
    Step {
        entity_kind: kind.to_owned(),
        change: Change::RemoveEntity {
            entity: NodeKey("entity-2".to_owned()),
        },
        confidence: Some(0.9),
    }
}

/// Byte ranges of found content, from `(start, end)` pairs.
pub fn spans(pairs: &[(usize, usize)]) -> Vec<std::ops::Range<usize>> {
    pairs.iter().map(|&(start, end)| start..end).collect()
}

/// A test check: finds every occurrence of `needle` in a value, as content of
/// its kind. It never runs in a deployment.
pub struct SubstringCheck {
    pub kind: SensitiveDataKind,
    pub needle: &'static str,
}

#[async_trait]
impl SensitiveDataCheck for SubstringCheck {
    fn kind(&self) -> SensitiveDataKind {
        self.kind
    }

    async fn check(&self, values: &[PlanValue]) -> Result<Verdict, DomainError> {
        let found = values
            .iter()
            .filter_map(|value| {
                let spans: Vec<_> = value
                    .text
                    .match_indices(self.needle)
                    .map(|(start, hit)| start..start + hit.len())
                    .collect();
                (!spans.is_empty()).then_some(Found {
                    at: value.at,
                    spans,
                })
            })
            .collect();
        Ok(Verdict {
            kind: self.kind,
            found,
        })
    }
}

/// A check that cannot answer, as a model check whose call failed.
pub struct FailingCheck(pub SensitiveDataKind);

#[async_trait]
impl SensitiveDataCheck for FailingCheck {
    fn kind(&self) -> SensitiveDataKind {
        self.0
    }

    async fn check(&self, _values: &[PlanValue]) -> Result<Verdict, DomainError> {
        Err(DomainError::Unavailable("model check timed out".to_owned()))
    }
}

/// A check that answers with a fixed verdict, whatever the values.
pub struct FixedCheck(pub SensitiveDataKind, pub Verdict);

#[async_trait]
impl SensitiveDataCheck for FixedCheck {
    fn kind(&self) -> SensitiveDataKind {
        self.0
    }

    async fn check(&self, _values: &[PlanValue]) -> Result<Verdict, DomainError> {
        Ok(self.1.clone())
    }
}

/// Keeps every block and redaction event, with its action.
#[derive(Default)]
pub struct RecordingAdmissionEvents {
    pub events: std::sync::Mutex<Vec<(&'static str, SensitiveDataEvent)>>,
}

impl RecordingAdmissionEvents {
    pub fn taken(&self) -> Vec<(&'static str, SensitiveDataEvent)> {
        self.events.lock().unwrap().clone()
    }
}

impl AdmissionEvents for RecordingAdmissionEvents {
    fn blocked(&self, event: SensitiveDataEvent) {
        self.events.lock().unwrap().push(("blocked", event));
    }

    fn redacted(&self, event: SensitiveDataEvent) {
        self.events.lock().unwrap().push(("redacted", event));
    }
}

/// The subject's settings, the same for every subject; or a failed read.
pub struct FixedSubjectSettings(pub Result<SubjectSettings, fn() -> DomainError>);

#[async_trait]
impl SubjectSettingsReader for FixedSubjectSettings {
    async fn read(
        &self,
        _ctx: &SecurityContext,
        _scope: &AccessScope,
        _key: SubjectKey,
    ) -> Result<SubjectSettings, DomainError> {
        self.0.map_err(|make| make())
    }
}

/// The tenant's admission rules, the same for every tenant; or a failed read.
pub struct FixedRules(pub Result<AdmissionRules, fn() -> DomainError>);

#[async_trait]
impl AdmissionRulesSource for FixedRules {
    async fn rules(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
    ) -> Result<AdmissionRules, DomainError> {
        self.0.clone().map_err(|make| make())
    }
}

/// Rules that let every plan in the tests through, with a confidence floor
/// of 0.6.
pub fn open_rules() -> AdmissionRules {
    AdmissionRules {
        trusted_connectors: Allowed::Any,
        confidence_floor: 0.6,
        entity_kinds: Allowed::Any,
        max_steps: 100,
        max_value_chars: 1000,
    }
}

/// Admission over fixed settings and rules, with recording events.
pub struct AdmissionFixture {
    pub settings: SubjectSettings,
    pub rules: AdmissionRules,
    pub events: Arc<RecordingAdmissionEvents>,
    pub drops: Arc<RecordingEvents>,
}

impl Default for AdmissionFixture {
    fn default() -> Self {
        Self {
            settings: SubjectSettings {
                personalization_enabled: true,
                erasure_in_progress: false,
            },
            rules: open_rules(),
            events: Arc::default(),
            drops: Arc::default(),
        }
    }
}

impl AdmissionFixture {
    pub fn build(&self) -> Admission {
        Admission::new(AdmissionPorts {
            settings: Arc::new(FixedSubjectSettings(Ok(self.settings))),
            rules: Arc::new(FixedRules(Ok(self.rules.clone()))),
            events: Arc::clone(&self.events) as Arc<dyn AdmissionEvents>,
            drops: Arc::clone(&self.drops) as Arc<dyn IntakeEvents>,
        })
    }
}

/// The security context and scope processing builds for a tenant.
pub fn processing_context(tenant_id: Uuid) -> (SecurityContext, AccessScope) {
    (context_in(tenant_id), AccessScope::for_tenant(tenant_id))
}

// --- The profile read ---

/// Stored facts a test gives, for every subject. It keeps each call: the
/// subject of the context it was called with, and the tenant and subject read.
pub struct FixedFacts {
    facts: Vec<crate::domain::profile_read::StoredFact>,
    links: Vec<crate::domain::profile_read::StoredLinkFact>,
    pub calls: std::sync::Mutex<Vec<(Uuid, SubjectKey)>>,
}

impl FixedFacts {
    pub fn new(facts: Vec<crate::domain::profile_read::StoredFact>) -> Self {
        Self::with_links(facts, Vec::new())
    }

    /// Stored facts and the links between them.
    pub fn with_links(
        facts: Vec<crate::domain::profile_read::StoredFact>,
        links: Vec<crate::domain::profile_read::StoredLinkFact>,
    ) -> Self {
        Self {
            facts,
            links,
            calls: std::sync::Mutex::default(),
        }
    }
}

#[async_trait]
impl crate::domain::profile_read::StoredProfiles for FixedFacts {
    async fn stored(
        &self,
        ctx: &SecurityContext,
        key: SubjectKey,
    ) -> Result<Vec<crate::domain::profile_read::StoredFact>, DomainError> {
        self.calls.lock().unwrap().push((ctx.subject_id(), key));
        Ok(self.facts.clone())
    }

    async fn links(
        &self,
        _ctx: &SecurityContext,
        _key: SubjectKey,
    ) -> Result<Vec<crate::domain::profile_read::StoredLinkFact>, DomainError> {
        Ok(self.links.clone())
    }
}

/// Keeps every profile read event.
#[derive(Default)]
pub struct RecordingProfileEvents {
    pub events: std::sync::Mutex<Vec<crate::domain::profile_read::ProfileReadEvent>>,
}

impl RecordingProfileEvents {
    pub fn taken(&self) -> Vec<crate::domain::profile_read::ProfileReadEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl crate::domain::profile_read::ProfileEvents for RecordingProfileEvents {
    fn read(&self, event: crate::domain::profile_read::ProfileReadEvent) {
        self.events.lock().unwrap().push(event);
    }
}

/// The profile read over `facts`, the subject settings in `db` with
/// personalization on by default, and the policy service `resolver`.
pub fn profile_service(
    db: &Db,
    resolver: Arc<dyn AuthZResolverApi>,
    facts: Vec<crate::domain::profile_read::StoredFact>,
    events: Arc<RecordingProfileEvents>,
    check: crate::domain::profile_read::CategoryCheck,
) -> crate::domain::profile_read::ProfileReadService {
    profile_service_over(
        db,
        resolver,
        Arc::new(FixedFacts::new(facts)),
        Uuid::new_v4(),
        events,
        check,
    )
}

/// The profile read over `profiles`, read as the processing identity
/// `identity`.
pub fn profile_service_over(
    db: &Db,
    resolver: Arc<dyn AuthZResolverApi>,
    profiles: Arc<dyn crate::domain::profile_read::StoredProfiles>,
    identity: Uuid,
    events: Arc<RecordingProfileEvents>,
    check: crate::domain::profile_read::CategoryCheck,
) -> crate::domain::profile_read::ProfileReadService {
    profile_service_reviewed(
        db,
        resolver,
        profiles,
        identity,
        events,
        check,
        Arc::default(),
    )
}

/// [`profile_service_over`] with the review requests `reviews`.
pub fn profile_service_reviewed(
    db: &Db,
    resolver: Arc<dyn AuthZResolverApi>,
    profiles: Arc<dyn crate::domain::profile_read::StoredProfiles>,
    identity: Uuid,
    events: Arc<RecordingProfileEvents>,
    check: crate::domain::profile_read::CategoryCheck,
    reviews: Arc<MemoryReviews>,
) -> crate::domain::profile_read::ProfileReadService {
    use crate::domain::profile_read::{ProfileEvents, ProfileReadPorts, ProfileReadService};
    ProfileReadService::new(
        ProfileReadPorts {
            settings: Arc::new(settings_service(db, Arc::clone(&resolver), true)),
            profiles,
            contexts: Arc::new(crate::infra::processing_contexts::ServiceIdentity::new(
                identity,
            )),
            events: events as Arc<dyn ProfileEvents>,
            reviews,
            retention: no_retention(),
        },
        PolicyEnforcer::new(resolver),
        check,
    )
}

/// A profile read with nothing stored, for tests of other routes.
pub fn idle_profile(
    db: &Db,
    resolver: Arc<dyn AuthZResolverApi>,
) -> Arc<crate::domain::profile_read::ProfileReadService> {
    Arc::new(profile_service(
        db,
        resolver,
        Vec::new(),
        Arc::default(),
        crate::domain::profile_read::CategoryCheck::OneCall,
    ))
}

// --- Graph storage ---

/// Admits every call, scoped to the caller's own tenant, like a real PDP.
pub struct AllowInOwnTenant;

#[async_trait]
impl AuthZResolverApi for AllowInOwnTenant {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let tenant = request
            .subject
            .properties
            .get("tenant_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .unwrap_or_else(Uuid::nil);
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        [tenant],
                    ))],
                }],
                ..Default::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Graph storage's real service over its in-memory store, with a policy
/// service that admits every call in the caller's tenant.
pub fn fake_graph_storage() -> Arc<dyn graph_storage_sdk::GraphStorageClientV1> {
    use graph_storage::config::GraphStorageConfig;
    use graph_storage::domain::embedding::{EmbeddingCoordinator, SpaceState};
    use graph_storage::domain::local_client::GraphStorageLocalClient;
    use graph_storage::domain::service::GraphServices;
    use graph_storage::infra::embedding::fake::FakeEmbeddingProvider;
    use graph_storage::infra::fake_store::{FakeGraphEngine, FakeGraphStore};

    let store = Arc::new(FakeGraphStore::new());
    let engine = Arc::new(FakeGraphEngine::new(Arc::clone(&store)));
    let embedding = EmbeddingCoordinator::new(
        Arc::new(FakeEmbeddingProvider::new(384)),
        SpaceState::Active { epoch: 1 },
        8 * 1024,
    );
    let services = Arc::new(GraphServices::new(
        GraphStorageConfig::default()
            .validated()
            .expect("the default configuration is valid"),
        store,
        engine,
        PolicyEnforcer::new(Arc::new(AllowInOwnTenant)),
        embedding,
    ));
    Arc::new(GraphStorageLocalClient::new(services))
}

/// The platform as graph storage asks it: every tenant is `state`.
struct EveryTenant(graph_storage::domain::offboarding::TenantState);

#[async_trait]
impl graph_storage::domain::offboarding::TenantDirectory for EveryTenant {
    async fn state(
        &self,
        _ctx: &SecurityContext,
        _tenant: Uuid,
        _within: std::time::Duration,
    ) -> Result<
        graph_storage::domain::offboarding::TenantState,
        graph_storage::domain::error::DomainError,
    > {
        Ok(self.0)
    }
}

/// Graph storage's real service over its in-memory store, as
/// [`fake_graph_storage`], where the platform says every tenant is deleted,
/// or every tenant is live; and the store, for graph storage's offboarding
/// worker. Only this module sees graph storage's own offboarding types.
pub fn fake_graph_storage_where_every_tenant_is(
    deleted: bool,
) -> (
    Arc<dyn graph_storage_sdk::GraphStorageClientV1>,
    Arc<graph_storage::infra::fake_store::FakeGraphStore>,
) {
    fake_graph_storage_under(deleted, Arc::new(AllowInOwnTenant))
}

/// The same, with the policy service `policy`.
pub fn fake_graph_storage_under(
    deleted: bool,
    policy: Arc<dyn AuthZResolverApi>,
) -> (
    Arc<dyn graph_storage_sdk::GraphStorageClientV1>,
    Arc<graph_storage::infra::fake_store::FakeGraphStore>,
) {
    use graph_storage::config::GraphStorageConfig;
    use graph_storage::domain::embedding::{EmbeddingCoordinator, SpaceState};
    use graph_storage::domain::local_client::GraphStorageLocalClient;
    use graph_storage::domain::service::GraphServices;
    use graph_storage::infra::embedding::fake::FakeEmbeddingProvider;
    use graph_storage::infra::fake_store::{FakeGraphEngine, FakeGraphStore};

    let store = Arc::new(FakeGraphStore::new());
    let services = GraphServices::new(
        GraphStorageConfig::default()
            .validated()
            .expect("the default configuration is valid"),
        Arc::clone(&store) as _,
        Arc::new(FakeGraphEngine::new(Arc::clone(&store))),
        PolicyEnforcer::new(policy),
        EmbeddingCoordinator::new(
            Arc::new(FakeEmbeddingProvider::new(384)),
            SpaceState::Active { epoch: 1 },
            8 * 1024,
        ),
    )
    .with_tenant_directory(Arc::new(EveryTenant(if deleted {
        graph_storage::domain::offboarding::TenantState::Deleted
    } else {
        graph_storage::domain::offboarding::TenantState::Live
    })));
    (
        Arc::new(GraphStorageLocalClient::new(Arc::new(services))),
        store,
    )
}

/// Run graph storage's offboarding worker once over `store`: every fenced
/// tenant's graph is removed.
pub async fn run_graph_offboarding(store: &graph_storage::infra::fake_store::FakeGraphStore) {
    use graph_storage::domain::offboarding::{WorkerSettings, WorkerState, run_pending};
    let settings = WorkerSettings::new(
        std::num::NonZeroU64::new(100).unwrap(),
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(10),
    )
    .unwrap();
    run_pending(
        store,
        settings,
        &mut WorkerState::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
}

/// Processing that runs without sensitive-data checks, as a deployment that
/// opted in.
pub fn unchecked_processing() -> crate::config::ProcessingConfig {
    crate::config::ProcessingConfig {
        promotion_signals: 1,
        run_without_sensitive_data_checks: true,
        ..crate::config::ProcessingConfig::default()
    }
}

/// Every header the security layer puts on Construct's answers, with its
/// value.
pub const SECURITY_HEADERS: [(&str, &str); 9] = [
    ("cache-control", "no-store"),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    (
        "content-security-policy",
        "default-src 'none'; frame-ancestors 'none'",
    ),
    ("referrer-policy", "no-referrer"),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=(), interest-cohort=()",
    ),
    ("cross-origin-resource-policy", "same-origin"),
    ("x-permitted-cross-domain-policies", "none"),
    ("x-dns-prefetch-control", "off"),
];

// --- Subject control ---

/// A stored fact of `category` with one property, stored at `stored_at`
/// seconds after the epoch.
pub fn stored_fact(
    category: crate::domain::profile::Category,
    property: &str,
    value: serde_json::Value,
    stored_at: i64,
) -> crate::domain::profile_read::StoredFact {
    crate::domain::profile_read::StoredFact {
        node_key: NodeKey(format!("construct:t:{}", Uuid::new_v4())),
        category,
        property: property.to_owned(),
        value,
        owner: None,
        learned: Vec::new(),
        sources: crate::domain::profile_read::Sources::default(),
        origin: crate::domain::profile_read::OriginKind::Connector,
        stored_at: time::OffsetDateTime::from_unix_timestamp(stored_at).unwrap(),
        produced_at: None,
    }
}

/// One subject's profile in memory: its version and live facts. It keeps
/// each read: the subject of the context it was read with, and the key.
/// With an owner, it is that subject's profile only, and any other key reads
/// as a subject without a profile. Each read takes `delay` first, and fails
/// as larger than one read takes while `too_large` is set. Its facts are in
/// profile generation `generation`.
#[derive(Default)]
pub struct MemoryProfile {
    pub version: std::sync::Mutex<Option<u64>>,
    pub generation: std::sync::atomic::AtomicU64,
    pub facts: std::sync::Mutex<Vec<crate::domain::profile_read::StoredFact>>,
    pub reads: std::sync::Mutex<Vec<(Uuid, SubjectKey)>>,
    pub delay: std::sync::Mutex<std::time::Duration>,
    pub too_large: std::sync::atomic::AtomicBool,
    pub owner: Option<SubjectKey>,
    /// Nodes of a kind the schema lost, which no read shows.
    pub orphans: std::sync::Mutex<Vec<crate::domain::profile_writes::Orphan>>,
}

impl MemoryProfile {
    pub fn with(facts: Vec<crate::domain::profile_read::StoredFact>) -> Arc<Self> {
        Arc::new(Self {
            version: std::sync::Mutex::new(Some(1)),
            facts: std::sync::Mutex::new(facts),
            owner: None,
            ..Self::default()
        })
    }

    /// The profile of `owner` alone.
    pub fn of(owner: SubjectKey, facts: Vec<crate::domain::profile_read::StoredFact>) -> Arc<Self> {
        Arc::new(Self {
            version: std::sync::Mutex::new(Some(1)),
            facts: std::sync::Mutex::new(facts),
            owner: Some(owner),
            ..Self::default()
        })
    }

    /// A subject without a profile yet: no version, no facts.
    pub fn empty() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn live(&self) -> Vec<crate::domain::profile_read::StoredFact> {
        self.facts.lock().unwrap().clone()
    }
}

#[async_trait]
impl crate::domain::profile_writes::SubjectProfiles for MemoryProfile {
    async fn facts(
        &self,
        ctx: &SecurityContext,
        key: SubjectKey,
    ) -> Result<crate::domain::profile_writes::SubjectFacts, DomainError> {
        self.reads.lock().unwrap().push((ctx.subject_id(), key));
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if self.too_large.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::ProfileFull(
                crate::domain::profile::FullProfile {
                    subject: key,
                    facts: crate::domain::profile::FactCount::AtLeast(1000),
                    limit: 999,
                },
            ));
        }
        let generation = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        if self.owner.is_some_and(|owner| owner != key) {
            return Ok(crate::domain::profile_writes::SubjectFacts {
                version: None,
                facts: Vec::new(),
                orphans: Vec::new(),
                generation,
            });
        }
        Ok(crate::domain::profile_writes::SubjectFacts {
            version: *self.version.lock().unwrap(),
            facts: self.live(),
            orphans: self.orphans.lock().unwrap().clone(),
            generation,
        })
    }
}

/// A plan writer over a [`MemoryProfile`]: it answers a conflict for the
/// first `conflicts` writes, each time as if someone else had written, and
/// then removes the plan's facts and moves the version on. It keeps every
/// plan and the subject of the context it was written with.
pub struct MemoryWriter {
    profile: Arc<MemoryProfile>,
    conflicts: std::sync::Mutex<u32>,
    /// Whether the write that answers a conflict also removed the plan's
    /// facts, as another writer removing the same fact would.
    racing: bool,
    pub plans: std::sync::Mutex<Vec<(Uuid, Plan)>>,
}

impl MemoryWriter {
    pub fn new(profile: Arc<MemoryProfile>, conflicts: u32) -> Arc<Self> {
        Arc::new(Self {
            profile,
            conflicts: std::sync::Mutex::new(conflicts),
            racing: false,
            plans: std::sync::Mutex::default(),
        })
    }

    /// A writer whose first write conflicts because another writer removed
    /// the plan's facts just before.
    pub fn racing(profile: Arc<MemoryProfile>) -> Arc<Self> {
        Arc::new(Self {
            profile,
            conflicts: std::sync::Mutex::new(1),
            racing: true,
            plans: std::sync::Mutex::default(),
        })
    }

    /// Apply the plan's removals, its entity replaces as a correction or an
    /// edit makes them, and its added entities, with the plan's origin. A
    /// subject's plan stores no fact, as the writer refuses one.
    fn remove(&self, plan: &Plan, store: bool) {
        use crate::domain::profile_read::OriginKind;
        let origin = match plan.origin {
            crate::domain::plan::Origin::Administrator { .. } => Some(OriginKind::Administrator),
            crate::domain::plan::Origin::Agent { .. } => Some(OriginKind::Agent),
            crate::domain::plan::Origin::Connector { .. } => Some(OriginKind::Connector),
            crate::domain::plan::Origin::Reviewer { .. } => Some(OriginKind::Reviewer),
            crate::domain::plan::Origin::Subject { .. }
            | crate::domain::plan::Origin::Retention
            | crate::domain::plan::Origin::Forget { .. } => None,
        };
        let removed: Vec<&NodeKey> = plan
            .steps
            .iter()
            .filter_map(|step| match &step.change {
                Change::RemoveEntity { entity } | Change::ReplaceEntity { old: entity, .. } => {
                    Some(entity)
                }
                _ => None,
            })
            .collect();
        self.profile
            .orphans
            .lock()
            .unwrap()
            .retain(|orphan| !removed.contains(&&orphan.node_key));
        let mut facts = self.profile.facts.lock().unwrap();
        let replaced: Vec<crate::domain::profile_read::StoredFact> = plan
            .steps
            .iter()
            .filter_map(|step| match &step.change {
                Change::ReplaceEntity {
                    old,
                    key,
                    properties,
                    ..
                } => {
                    let category = facts.iter().find(|fact| &fact.node_key == old)?.category;
                    let property = properties.first()?;
                    Some(crate::domain::profile_read::StoredFact {
                        node_key: key.clone(),
                        category,
                        property: property.name.clone(),
                        value: property.value.clone(),
                        owner: None,
                        learned: Vec::new(),
                        sources: crate::domain::profile_read::Sources::default(),
                        origin: origin?,
                        stored_at: time::OffsetDateTime::now_utc(),
                        produced_at: None,
                    })
                }
                Change::AddEntity {
                    key, properties, ..
                } => {
                    let property = properties.first()?;
                    Some(crate::domain::profile_read::StoredFact {
                        node_key: key.clone(),
                        category: crate::domain::profile::Category::from_name(
                            crate::domain::profile::profile_schema(),
                            &step.entity_kind,
                        )?,
                        property: property.name.clone(),
                        value: property.value.clone(),
                        owner: None,
                        learned: Vec::new(),
                        sources: crate::domain::profile_read::Sources::default(),
                        origin: origin?,
                        stored_at: time::OffsetDateTime::now_utc(),
                        produced_at: None,
                    })
                }
                _ => None,
            })
            .collect();
        // A removal takes the nodes the node owns with it, as the writer does.
        let ownership = crate::domain::profile::owners(
            facts
                .iter()
                .map(|fact| (&fact.node_key, fact.owner.as_ref())),
        );
        let taken: Vec<NodeKey> = plan
            .steps
            .iter()
            .filter_map(|step| match &step.change {
                Change::RemoveEntity { entity } => Some(entity),
                _ => None,
            })
            .flat_map(|entity| crate::domain::profile::owned_by(&ownership, entity))
            .collect();
        facts.retain(|fact| !removed.contains(&&fact.node_key) && !taken.contains(&fact.node_key));
        if store {
            facts.extend(replaced);
            for fact in facts
                .iter_mut()
                .filter(|fact| plan.forgetting.nodes.contains(&fact.node_key))
            {
                let records = &plan.forgetting.records;
                fact.sources
                    .records
                    .retain(|record| !records.contains(record));
                fact.sources
                    .older
                    .retain(|place| !records.iter().any(|record| place.is_of(record)));
                if fact
                    .sources
                    .value_from
                    .as_ref()
                    .is_some_and(|record| records.contains(record))
                {
                    fact.sources.value_from = None;
                }
            }
        }
    }

    pub fn plans(&self) -> Vec<Plan> {
        self.plans
            .lock()
            .unwrap()
            .iter()
            .map(|(_, plan)| plan.clone())
            .collect()
    }
}

#[async_trait]
impl crate::domain::planner::processing::PlanWriter for MemoryWriter {
    async fn write_by(
        &self,
        ctx: &SecurityContext,
        plan: &Plan,
        _deadline: tokio::time::Instant,
    ) -> Result<crate::domain::planner::processing::Written, DomainError> {
        use crate::domain::planner::processing::Written;
        self.plans
            .lock()
            .unwrap()
            .push((ctx.subject_id(), plan.clone()));
        let mut version = self.profile.version.lock().unwrap();
        if *version != plan.profile_version {
            return Ok(Written::Conflict);
        }
        let mut conflicts = self.conflicts.lock().unwrap();
        *version = Some(version.unwrap_or(0) + 1);
        if *conflicts > 0 {
            *conflicts -= 1;
            if self.racing {
                self.remove(plan, false);
            }
            return Ok(Written::Conflict);
        }
        self.remove(plan, true);
        Ok(Written::Stored)
    }
}

/// Keeps every Subject Control event.
#[derive(Default)]
pub struct RecordingSubjectControlEvents {
    pub events: std::sync::Mutex<Vec<crate::domain::subject_control::SubjectControlEvent>>,
}

impl RecordingSubjectControlEvents {
    pub fn taken(&self) -> Vec<crate::domain::subject_control::SubjectControlEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl crate::domain::subject_control::SubjectControlEvents for RecordingSubjectControlEvents {
    fn record(&self, event: crate::domain::subject_control::SubjectControlEvent) {
        self.events.lock().unwrap().push(event);
    }
}

/// The profile writes over `profile` and `writer`, read and written as the
/// processing identity `identity`, with at most two reruns.
pub fn profile_writes<W: crate::domain::planner::processing::PlanWriter + 'static>(
    profile: Arc<MemoryProfile>,
    writer: Arc<W>,
    identity: Option<Uuid>,
) -> crate::domain::profile_writes::ProfileWrites {
    let contexts: Arc<dyn crate::domain::planner::processing::ProcessingContexts> = match identity {
        Some(identity) => Arc::new(crate::infra::processing_contexts::ServiceIdentity::new(
            identity,
        )),
        None => Arc::new(NoProcessingIdentity),
    };
    crate::domain::profile_writes::ProfileWrites::new(profile, writer, contexts, 2)
}

/// Subject Control over `profile` and `writer`, read and written as the
/// processing identity `identity`, with the settings `settings`, the policy
/// service `resolver`, and at most two reruns.
pub fn subject_control(
    resolver: Arc<dyn AuthZResolverApi>,
    profile: Arc<MemoryProfile>,
    writer: Arc<MemoryWriter>,
    settings: Arc<dyn SubjectSettingsReader>,
    events: Arc<RecordingSubjectControlEvents>,
    identity: Option<Uuid>,
) -> crate::domain::subject_control::SubjectControlService {
    subject_control_reviewed(
        resolver,
        Arc::new(profile_writes(profile, writer, identity)),
        settings,
        events,
        Arc::default(),
        Arc::default(),
    )
}

/// Subject Control over `writes`, with the review requests `reviews` and
/// their events.
pub fn subject_control_reviewed(
    resolver: Arc<dyn AuthZResolverApi>,
    writes: Arc<crate::domain::profile_writes::ProfileWrites>,
    settings: Arc<dyn SubjectSettingsReader>,
    events: Arc<RecordingSubjectControlEvents>,
    reviews: Arc<MemoryReviews>,
    review_events: Arc<RecordingReviewEvents>,
) -> crate::domain::subject_control::SubjectControlService {
    use crate::domain::subject_control::{SubjectControlPorts, SubjectControlService};
    SubjectControlService::new(
        SubjectControlPorts {
            writes,
            settings,
            events,
            reviews,
            review_events,
        },
        PolicyEnforcer::new(resolver),
    )
}

/// No processing identity: every tenant is not configured.
pub struct NoProcessingIdentity;

#[async_trait]
impl crate::domain::planner::processing::ProcessingContexts for NoProcessingIdentity {
    async fn for_tenant(
        &self,
        _tenant_id: Uuid,
    ) -> Result<(SecurityContext, AccessScope), DomainError> {
        Err(DomainError::NotConfigured(
            "no processing identity is configured".to_owned(),
        ))
    }
}

// --- Review requests ---

/// One stored request with the claim that holds it, if any: the claim's id
/// and when it was taken.
pub type HeldRequest = (
    crate::domain::review_queue::ReviewRequest,
    Option<(Uuid, time::OffsetDateTime)>,
);

/// [`ReviewRequests`](crate::domain::review_queue::ReviewRequests) in memory,
/// newest first, with each request's claim. Pages hold every match; paging is
/// the store's own test. The scope is not applied; the store's tests show it.
#[derive(Default)]
pub struct MemoryReviews {
    pub requests: std::sync::Mutex<Vec<HeldRequest>>,
    /// Fail every call as unavailable.
    pub down: std::sync::atomic::AtomicBool,
    /// Close each request as deleted by its subject right after its claim
    /// recorded a write, as the subject's delete would while a reviewer's
    /// write runs.
    pub deleted_while_written: std::sync::atomic::AtomicBool,
    /// Fail a reviewer's close as unavailable, and nothing else.
    pub close_fails: std::sync::atomic::AtomicBool,
    /// Close each request as deleted by its subject right before a claim
    /// records a write, so the record finds it closed.
    pub deleted_before_pend: std::sync::atomic::AtomicBool,
    /// The scope of each read of the facts under review.
    pub under_review_scopes: std::sync::Mutex<Vec<AccessScope>>,
    /// Find no request by fact this many times, as a flag that came in
    /// after the read would.
    pub hide_next: std::sync::atomic::AtomicU32,
    /// Fail the close of an open request on a fact as unavailable, and
    /// nothing else.
    pub close_open_fails: std::sync::atomic::AtomicBool,
    /// Fail the close of an open request on this fact as unavailable, and of no other.
    pub close_open_fails_on: std::sync::Mutex<Option<crate::domain::plan::NodeKey>>,
    /// Fail the next close of an open request on this fact as unavailable, once.
    pub close_open_fails_once_on: std::sync::Mutex<Option<crate::domain::plan::NodeKey>>,
    /// Answer each claim this long after taking it, as a slow database
    /// that committed would.
    pub claim_delay: std::sync::Mutex<std::time::Duration>,
    /// Answer each record of a write this long after making it.
    pub pend_delay: std::sync::Mutex<std::time::Duration>,
    /// How many closes of an open request on a fact were asked for.
    pub close_open_calls: std::sync::atomic::AtomicUsize,
    /// What each request's claim recorded, by request id.
    pub pending:
        std::sync::Mutex<std::collections::HashMap<Uuid, crate::domain::review_queue::Closed>>,
}

impl MemoryReviews {
    pub fn all(&self) -> Vec<crate::domain::review_queue::ReviewRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(request, _)| request.clone())
            .collect()
    }

    /// Whether each request is held by a claim, in the order of [`Self::all`].
    pub fn held(&self) -> Vec<bool> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, claim)| claim.is_some())
            .collect()
    }

    /// Hold the first request by another resolution, claimed at `at`.
    pub fn hold_first(&self, at: time::OffsetDateTime) {
        self.requests.lock().unwrap()[0].1 = Some((Uuid::new_v4(), at));
    }

    /// Move the claim on the first request back to `at`, as if it had been
    /// taken then.
    pub fn claimed_first_at(&self, at: time::OffsetDateTime) {
        if let Some((_, since)) = &mut self.requests.lock().unwrap()[0].1 {
            *since = at;
        }
    }

    /// What the claim on `request_id` recorded.
    pub fn pending_of(&self, request_id: Uuid) -> Option<crate::domain::review_queue::Closed> {
        self.pending.lock().unwrap().get(&request_id).cloned()
    }

    /// An open request on `fact`, created `seconds` after the epoch, as if
    /// the subject had flagged it.
    pub fn open_on_at(
        &self,
        key: SubjectKey,
        fact: &crate::domain::profile_read::StoredFact,
        seconds: i64,
    ) -> crate::domain::review_queue::ReviewRequest {
        use crate::domain::review_queue::{ReviewRequest, ReviewStatus};
        let request = ReviewRequest {
            id: Uuid::new_v4(),
            tenant_id: key.tenant_id,
            subject_id: key.subject_id,
            fact_id: fact.node_key.clone(),
            category: fact.category,
            property: fact.property.clone(),
            comment: None,
            created_at: time::OffsetDateTime::from_unix_timestamp(seconds).unwrap(),
            status: ReviewStatus::Open {
                value: fact.value.clone(),
            },
        };
        self.requests
            .lock()
            .unwrap()
            .insert(0, (request.clone(), None));
        request
    }

    /// An open request on `fact`, as if the subject had flagged it.
    pub fn open_on(&self, key: SubjectKey, fact: &crate::domain::profile_read::StoredFact) {
        self.open_on_at(key, fact, 1_000);
    }

    fn check(&self) -> Result<(), DomainError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            Err(DomainError::Unavailable("the database is down".to_owned()))
        } else {
            Ok(())
        }
    }

    fn close_where(
        &self,
        matches: impl Fn(
            &crate::domain::review_queue::ReviewRequest,
            Option<(Uuid, time::OffsetDateTime)>,
        ) -> bool,
        closed: &crate::domain::review_queue::Closed,
    ) -> Option<crate::domain::review_queue::ReviewRequest> {
        use crate::domain::review_queue::ReviewStatus;
        let mut requests = self.requests.lock().unwrap();
        let (request, claim) = requests
            .iter_mut()
            .find(|(r, claim)| r.is_open() && matches(r, *claim))?;
        request.status = ReviewStatus::Closed(closed.clone());
        *claim = None;
        self.pending.lock().unwrap().remove(&request.id);
        Some(request.clone())
    }

    fn page(
        items: Vec<crate::domain::review_queue::ReviewRequest>,
    ) -> toolkit_odata::Page<crate::domain::review_queue::ReviewRequest> {
        let limit = items.len() as u64;
        toolkit_odata::Page {
            items,
            page_info: toolkit_odata::PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit,
            },
        }
    }
}

#[async_trait]
impl crate::domain::review_queue::FactsUnderReview for MemoryReviews {
    async fn under_review(
        &self,
        scope: &AccessScope,
        key: SubjectKey,
    ) -> Result<std::collections::BTreeSet<crate::domain::plan::NodeKey>, DomainError> {
        self.under_review_scopes.lock().unwrap().push(scope.clone());
        self.check()?;
        Ok(self
            .all()
            .into_iter()
            .filter(|r| r.subject() == key && r.is_open())
            .map(|r| r.fact_id)
            .collect())
    }
}

#[async_trait]
impl crate::domain::review_queue::ReviewRequests for MemoryReviews {
    async fn open(
        &self,
        _scope: &AccessScope,
        new: crate::domain::review_queue::NewReviewRequest,
    ) -> Result<crate::domain::review_queue::Opened, DomainError> {
        use crate::domain::review_queue::{Opened, ReviewRequest, ReviewStatus};
        self.check()?;
        let mut requests = self.requests.lock().unwrap();
        if requests.iter().any(|(r, _)| {
            r.tenant_id == new.key.tenant_id && r.fact_id == new.fact_id && r.is_open()
        }) {
            return Ok(Opened::AlreadyOpen);
        }
        let request = ReviewRequest {
            id: new.id,
            tenant_id: new.key.tenant_id,
            subject_id: new.key.subject_id,
            fact_id: new.fact_id,
            category: new.category,
            property: new.property,
            comment: new.comment,
            created_at: new.created_at,
            status: ReviewStatus::Open { value: new.value },
        };
        requests.insert(0, (request.clone(), None));
        Ok(Opened::Opened(Box::new(request)))
    }

    async fn find(
        &self,
        _scope: &AccessScope,
        key: crate::domain::review_queue::RequestKey,
    ) -> Result<Option<crate::domain::review_queue::ReviewRequest>, DomainError> {
        self.check()?;
        Ok(self.all().into_iter().find(|r| r.key() == key))
    }

    async fn claim(
        &self,
        _scope: &AccessScope,
        key: crate::domain::review_queue::RequestKey,
        claim: crate::domain::review_queue::ClaimId,
        at: time::OffsetDateTime,
        hold: std::time::Duration,
    ) -> Result<crate::domain::review_queue::Claimed, DomainError> {
        use crate::domain::review_queue::Claimed;
        self.check()?;
        let claimed = (|| {
            let mut requests = self.requests.lock().unwrap();
            let Some((request, holder)) = requests.iter_mut().find(|(r, _)| r.key() == key) else {
                return Claimed::Closed;
            };
            if !request.is_open() {
                return Claimed::Closed;
            }
            if holder.is_some_and(|(_, since)| since >= at - hold) {
                return Claimed::Held;
            }
            *holder = Some((claim.0, at));
            let claimed = request.clone();
            let pending = self.pending_of(request.id);
            Claimed::Taken {
                request: Box::new(claimed),
                pending,
            }
        })();
        let delay = *self.claim_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(claimed)
    }

    async fn pend(
        &self,
        _scope: &AccessScope,
        key: crate::domain::review_queue::RequestKey,
        claim: crate::domain::review_queue::ClaimId,
        pending: &crate::domain::review_queue::Closed,
    ) -> Result<bool, DomainError> {
        self.check()?;
        if self
            .deleted_before_pend
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let subject = |r: &crate::domain::review_queue::ReviewRequest| r.subject_id;
            let by = self.all().iter().find(|r| r.key() == key).map(subject);
            self.close_where(
                |r, _| r.key() == key,
                &crate::domain::review_queue::Closed {
                    outcome: crate::domain::review_queue::ReviewOutcome::Deleted,
                    by: by.unwrap_or_default(),
                    at: time::OffsetDateTime::now_utc(),
                    reason: None,
                },
            );
        }
        let held = self.requests.lock().unwrap().iter().any(|(request, held)| {
            request.key() == key && request.is_open() && held.is_some_and(|(id, _)| id == claim.0)
        });
        if held {
            self.pending.lock().unwrap().insert(key.id, pending.clone());
        }
        if held
            && self
                .deleted_while_written
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            let subject = |r: &crate::domain::review_queue::ReviewRequest| r.subject_id;
            let by = self.all().iter().find(|r| r.key() == key).map(subject);
            self.close_where(
                |r, _| r.key() == key,
                &crate::domain::review_queue::Closed {
                    outcome: crate::domain::review_queue::ReviewOutcome::Deleted,
                    by: by.unwrap_or_default(),
                    at: time::OffsetDateTime::now_utc(),
                    reason: None,
                },
            );
        }
        let delay = *self.pend_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(held)
    }

    async fn release(
        &self,
        _scope: &AccessScope,
        key: crate::domain::review_queue::RequestKey,
        claim: crate::domain::review_queue::ClaimId,
    ) -> Result<(), DomainError> {
        self.check()?;
        for (request, held) in self.requests.lock().unwrap().iter_mut() {
            if request.key() == key && held.is_some_and(|(id, _)| id == claim.0) {
                *held = None;
                self.pending.lock().unwrap().remove(&key.id);
            }
        }
        Ok(())
    }

    async fn close(
        &self,
        _scope: &AccessScope,
        key: crate::domain::review_queue::RequestKey,
        claim: crate::domain::review_queue::ClaimId,
        closed: &crate::domain::review_queue::Closed,
    ) -> Result<Option<crate::domain::review_queue::ReviewRequest>, DomainError> {
        self.check()?;
        if self.close_fails.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable("the close failed".to_owned()));
        }
        Ok(self.close_where(
            |r, held| r.key() == key && held.is_some_and(|(id, _)| id == claim.0),
            closed,
        ))
    }

    async fn open_request_on(
        &self,
        _scope: &AccessScope,
        key: SubjectKey,
        fact_id: &crate::domain::plan::NodeKey,
    ) -> Result<
        Option<(
            crate::domain::review_queue::ReviewRequest,
            Option<crate::domain::review_queue::Closed>,
        )>,
        DomainError,
    > {
        self.check()?;
        let Some(request) = self
            .all()
            .into_iter()
            .find(|r| r.is_open() && r.subject() == key && &r.fact_id == fact_id)
        else {
            return Ok(None);
        };
        let recorded = self.pending.lock().unwrap().get(&request.id).cloned();
        Ok(Some((request, recorded)))
    }

    async fn close_open(
        &self,
        _scope: &AccessScope,
        key: crate::domain::review_queue::RequestKey,
        recorded: Option<&crate::domain::review_queue::Closed>,
        closed: &crate::domain::review_queue::Closed,
    ) -> Result<Option<crate::domain::review_queue::ReviewRequest>, DomainError> {
        self.check()?;
        self.close_open_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self
            .close_open_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        let failing_once = {
            let mut once = self.close_open_fails_once_on.lock().unwrap();
            let fails = once.as_ref().is_some_and(|failing| {
                self.requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(request, _)| request.id == key.id && &request.fact_id == failing)
            });
            if fails {
                *once = None;
            }
            fails
        };
        if failing_once {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        if let Some(failing) = self.close_open_fails_on.lock().unwrap().as_ref()
            && self
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|(request, _)| request.id == key.id && &request.fact_id == failing)
        {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        let now = self.pending.lock().unwrap().get(&key.id).cloned();
        if now.as_ref() != recorded {
            return Ok(None);
        }
        Ok(self.close_where(|r, _| r.key() == key, closed))
    }

    async fn latest_on(
        &self,
        _scope: &AccessScope,
        key: SubjectKey,
        fact_ids: &[crate::domain::plan::NodeKey],
    ) -> Result<Vec<crate::domain::review_queue::ReviewRequest>, DomainError> {
        self.check()?;
        if self
            .hide_next
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok()
        {
            return Ok(Vec::new());
        }
        let mut requests: Vec<_> = self
            .all()
            .into_iter()
            .filter(|r| r.subject() == key && fact_ids.contains(&r.fact_id))
            .collect();
        requests.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        let mut seen = std::collections::BTreeSet::new();
        requests.retain(|r| seen.insert(r.fact_id.clone()));
        Ok(requests)
    }

    async fn of_subject(
        &self,
        _scope: &AccessScope,
        key: SubjectKey,
    ) -> Result<Vec<crate::domain::review_queue::ReviewRequest>, DomainError> {
        self.check()?;
        Ok(self
            .all()
            .into_iter()
            .filter(|r| r.subject() == key)
            .collect())
    }

    async fn subject_page(
        &self,
        scope: &AccessScope,
        key: SubjectKey,
        _query: &toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<crate::domain::review_queue::ReviewRequest>, DomainError> {
        Ok(Self::page(
            crate::domain::review_queue::ReviewRequests::of_subject(self, scope, key).await?,
        ))
    }

    async fn open_page(
        &self,
        _scope: &AccessScope,
        tenant_id: Uuid,
        _query: &toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<crate::domain::review_queue::ReviewRequest>, DomainError> {
        self.check()?;
        let mut open: Vec<_> = self
            .all()
            .into_iter()
            .filter(|r| r.tenant_id == tenant_id && r.is_open())
            .collect();
        open.reverse();
        Ok(Self::page(open))
    }
}

/// Keeps every Review Queue event.
#[derive(Default)]
pub struct RecordingReviewEvents {
    pub events: std::sync::Mutex<Vec<crate::domain::review_queue::ReviewQueueEvent>>,
}

impl RecordingReviewEvents {
    pub fn taken(&self) -> Vec<crate::domain::review_queue::ReviewQueueEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl crate::domain::review_queue::ReviewQueueEvents for RecordingReviewEvents {
    fn record(&self, event: crate::domain::review_queue::ReviewQueueEvent) {
        self.events.lock().unwrap().push(event);
    }
}

/// Keeps every Administrator Fact Management event.
#[derive(Default)]
pub struct RecordingAdminEvents {
    pub events: std::sync::Mutex<Vec<crate::domain::admin_facts::AdminFactsEvent>>,
}

impl RecordingAdminEvents {
    pub fn taken(&self) -> Vec<crate::domain::admin_facts::AdminFactsEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl crate::domain::admin_facts::AdminFactsEvents for RecordingAdminEvents {
    fn record(&self, event: crate::domain::admin_facts::AdminFactsEvent) {
        self.events.lock().unwrap().push(event);
    }
}

// --- Deletion ---

/// [`DeletionStore`](crate::domain::deletion::DeletionStore) in memory: the
/// marks with their time, and every finish and expiry asked for. The scope
/// is not applied; the store's own tests show it.
#[derive(Default)]
pub struct MemoryDeletionStore {
    pub marks: std::sync::Mutex<std::collections::BTreeMap<(Uuid, Uuid), time::OffsetDateTime>>,
    /// Each subject's profile generation, 0 when not listed; a finish moves
    /// it on.
    pub generations: std::sync::Mutex<std::collections::BTreeMap<(Uuid, Uuid), u64>>,
    /// When the leader's job last tried each erasure under way.
    pub attempts: std::sync::Mutex<std::collections::BTreeMap<(Uuid, Uuid), time::OffsetDateTime>>,
    pub finished: std::sync::Mutex<Vec<SubjectKey>>,
    pub expired: std::sync::Mutex<Vec<(Uuid, time::OffsetDateTime)>>,
    pub tenants: std::sync::Mutex<std::collections::BTreeSet<Uuid>>,
    /// Refuse every mark as out of scope.
    pub out_of_scope: std::sync::atomic::AtomicBool,
    /// What each expiry reports it removed.
    pub expired_rows: std::sync::Mutex<crate::domain::deletion::ExpiredRows>,
    /// Find every mark gone at the finish, as if another run finished it.
    pub finish_lost: std::sync::atomic::AtomicBool,
    /// Fail the expiry of this tenant.
    pub failing_tenant: std::sync::Mutex<Option<Uuid>>,
    /// Fail the list of tenants.
    pub tenants_down: std::sync::atomic::AtomicBool,
    /// Fail the list of erasures under way.
    pub under_way_down: std::sync::atomic::AtomicBool,
    /// Fail every note of an attempt.
    pub attempts_down: std::sync::atomic::AtomicBool,
    /// The tenants tenant exit emptied, in order, each with the scope it
    /// was emptied under.
    pub emptied: std::sync::Mutex<Vec<(Uuid, AccessScope)>>,
    /// What each emptying of a tenant reports it removed.
    pub tenant_rows: std::sync::Mutex<crate::domain::tenant_exit::TenantRows>,
    /// Fail every emptying of a tenant.
    pub emptying_down: std::sync::atomic::AtomicBool,
    /// Fail every forgetting of a tenant.
    pub forgetting_down: std::sync::atomic::AtomicBool,
    /// The tenants tenant exit stopped keeping, in order, each with the
    /// scope it was forgotten under.
    pub forgotten: std::sync::Mutex<Vec<(Uuid, AccessScope)>>,
}

impl MemoryDeletionStore {
    /// Mark `key` as erasing since `at`.
    pub fn mark_at(&self, key: SubjectKey, at: time::OffsetDateTime) {
        self.marks
            .lock()
            .unwrap()
            .insert((key.tenant_id, key.subject_id), at);
    }

    pub fn is_marked(&self, key: SubjectKey) -> bool {
        self.marks
            .lock()
            .unwrap()
            .contains_key(&(key.tenant_id, key.subject_id))
    }

    pub fn finished(&self) -> Vec<SubjectKey> {
        self.finished.lock().unwrap().clone()
    }

    /// The tenants tenant exit emptied, in order.
    pub fn emptied(&self) -> Vec<Uuid> {
        let emptied = self.emptied.lock().unwrap();
        emptied.iter().map(|(tenant, _)| *tenant).collect()
    }

    /// The tenants tenant exit stopped keeping, in order.
    pub fn forgotten(&self) -> Vec<Uuid> {
        let forgotten = self.forgotten.lock().unwrap();
        forgotten.iter().map(|(tenant, _)| *tenant).collect()
    }

    /// Whether `tenant_id` is among the tenants kept.
    pub fn keeps(&self, tenant_id: Uuid) -> bool {
        let tenants = self.tenants.lock().unwrap();
        tenants.contains(&tenant_id)
    }

    /// Keep `tenants`, as their rows or a write would.
    pub fn keep(&self, tenants: impl IntoIterator<Item = Uuid>) {
        self.tenants.lock().unwrap().extend(tenants);
    }
}

#[async_trait]
impl crate::domain::deletion::KnownTenants for MemoryDeletionStore {
    async fn note(&self, tenant_id: Uuid) -> Result<(), DomainError> {
        self.tenants.lock().unwrap().insert(tenant_id);
        Ok(())
    }
}

#[async_trait]
impl crate::domain::deletion::DeletionStore for MemoryDeletionStore {
    async fn mark(
        &self,
        _scope: &AccessScope,
        key: SubjectKey,
        at: time::OffsetDateTime,
    ) -> Result<crate::domain::subject_settings::SettingsWrite, DomainError> {
        use crate::domain::subject_settings::{ScopeRefusal, SettingsWrite};
        if self.out_of_scope.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(SettingsWrite::OutOfScope(ScopeRefusal::NotCovered));
        }
        self.marks
            .lock()
            .unwrap()
            .entry((key.tenant_id, key.subject_id))
            .or_insert(at);
        Ok(SettingsWrite::Written)
    }

    async fn marked(
        &self,
        _scope: &AccessScope,
        key: SubjectKey,
    ) -> Result<Option<crate::domain::deletion::Mark>, DomainError> {
        let id = (key.tenant_id, key.subject_id);
        let at = self.marks.lock().unwrap().get(&id).copied();
        let generation = self
            .generations
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .unwrap_or(0);
        Ok(at.map(|at| crate::domain::deletion::Mark { at, generation }))
    }

    async fn finish(
        &self,
        _scope: &AccessScope,
        key: SubjectKey,
        marked_at: time::OffsetDateTime,
    ) -> Result<bool, DomainError> {
        if self.finish_lost.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(false);
        }
        let removed = {
            let mut marks = self.marks.lock().unwrap();
            let id = (key.tenant_id, key.subject_id);
            marks.get(&id) == Some(&marked_at) && marks.remove(&id).is_some()
        };
        if removed {
            let id = (key.tenant_id, key.subject_id);
            self.attempts.lock().unwrap().remove(&id);
            *self.generations.lock().unwrap().entry(id).or_insert(0) += 1;
            self.finished.lock().unwrap().push(key);
        }
        Ok(removed)
    }

    async fn attempted(
        &self,
        key: SubjectKey,
        at: time::OffsetDateTime,
    ) -> Result<(), DomainError> {
        if self.attempts_down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        if self.is_marked(key) {
            self.attempts
                .lock()
                .unwrap()
                .insert((key.tenant_id, key.subject_id), at);
        }
        Ok(())
    }

    async fn under_way(
        &self,
        marked_before: time::OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<SubjectKey>, DomainError> {
        if self
            .under_way_down
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        let attempts = self.attempts.lock().unwrap().clone();
        let mut stopped: Vec<(time::OffsetDateTime, SubjectKey)> = self
            .marks
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, at)| **at < marked_before)
            .map(|(id, at)| {
                (
                    attempts.get(id).copied().unwrap_or(*at),
                    SubjectKey {
                        tenant_id: id.0,
                        subject_id: id.1,
                    },
                )
            })
            .collect();
        stopped.sort_by_key(|(at, _)| *at);
        Ok(stopped
            .into_iter()
            .take(usize::try_from(limit).unwrap())
            .map(|(_, key)| key)
            .collect())
    }

    async fn expire(
        &self,
        _scope: &AccessScope,
        tenant_id: Uuid,
        before: time::OffsetDateTime,
    ) -> Result<crate::domain::deletion::ExpiredRows, DomainError> {
        if *self.failing_tenant.lock().unwrap() == Some(tenant_id) {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        self.expired.lock().unwrap().push((tenant_id, before));
        Ok(*self.expired_rows.lock().unwrap())
    }

    async fn tenants(&self) -> Result<std::collections::BTreeSet<Uuid>, DomainError> {
        if self.tenants_down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        Ok(self.tenants.lock().unwrap().clone())
    }
}

#[async_trait]
impl crate::domain::tenant_exit::TenantTables for MemoryDeletionStore {
    async fn remove_tenant(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
    ) -> Result<crate::domain::tenant_exit::TenantRows, DomainError> {
        if self.emptying_down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        self.emptied
            .lock()
            .unwrap()
            .push((tenant_id, scope.clone()));
        Ok(*self.tenant_rows.lock().unwrap())
    }

    async fn forget_tenant(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
    ) -> Result<bool, DomainError> {
        if self
            .forgetting_down
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        let kept = self.tenants.lock().unwrap().remove(&tenant_id);
        if kept {
            self.forgotten
                .lock()
                .unwrap()
                .push((tenant_id, scope.clone()));
        }
        Ok(kept)
    }
}

/// [`TenantStatuses`](crate::domain::tenant_exit::TenantStatuses) with a
/// status per tenant, `Present` for any other, or a resolver that is down
/// for a tenant; it keeps the tenants asked about, as whom.
#[derive(Default)]
pub struct ScriptedStatuses {
    pub statuses: std::sync::Mutex<
        std::collections::BTreeMap<Uuid, crate::domain::tenant_exit::TenantStatus>,
    >,
    /// The tenants the resolver fails for, with the error it gives.
    pub down: std::sync::Mutex<std::collections::BTreeMap<Uuid, String>>,
    /// The tenants whose failure a rerun does not cure.
    pub refused: std::sync::Mutex<std::collections::BTreeSet<Uuid>>,
    /// Panic when asked about this tenant.
    pub panic_for: std::sync::Mutex<Option<Uuid>>,
    pub asked: std::sync::Mutex<Vec<(Uuid, Uuid)>>,
}

impl ScriptedStatuses {
    /// Answer `status` for `tenant_id`.
    pub fn set(&self, tenant_id: Uuid, status: crate::domain::tenant_exit::TenantStatus) {
        self.statuses.lock().unwrap().insert(tenant_id, status);
    }

    /// Fail every question about `tenant_id` as unavailable.
    pub fn fail(&self, tenant_id: Uuid) {
        self.down
            .lock()
            .unwrap()
            .insert(tenant_id, "the tenant resolver is down".to_owned());
    }

    /// The tenants asked about, each with the tenant of the context that asked.
    pub fn asked(&self) -> Vec<(Uuid, Uuid)> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl crate::domain::tenant_exit::TenantStatuses for ScriptedStatuses {
    async fn status(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<crate::domain::tenant_exit::TenantStatus, DomainError> {
        self.asked
            .lock()
            .unwrap()
            .push((tenant_id, ctx.subject_tenant_id()));
        let panics = *self.panic_for.lock().unwrap() == Some(tenant_id);
        assert!(!panics, "the tenant resolver panicked");
        if let Some(error) = self.down.lock().unwrap().get(&tenant_id) {
            return Err(DomainError::Unavailable(error.clone()));
        }
        if self.refused.lock().unwrap().contains(&tenant_id) {
            return Err(DomainError::internal(
                "the tenant resolver refused Construct",
            ));
        }
        Ok(self
            .statuses
            .lock()
            .unwrap()
            .get(&tenant_id)
            .copied()
            .unwrap_or(crate::domain::tenant_exit::TenantStatus::Present))
    }
}

/// No tenant resolver: every status is not configured, so no tenant exits.
pub struct NoTenantResolver;

#[async_trait]
impl crate::domain::tenant_exit::TenantStatuses for NoTenantResolver {
    async fn status(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
    ) -> Result<crate::domain::tenant_exit::TenantStatus, DomainError> {
        Err(DomainError::NotConfigured(
            "no tenant resolver is registered".to_owned(),
        ))
    }
}

/// [`GraphOffboarding`](crate::domain::tenant_exit::GraphOffboarding) that
/// answers from a script, then `Done`, and keeps each tenant asked for, with
/// the tenant of the context that asked.
#[derive(Default)]
pub struct ScriptedOffboarding {
    pub answers: std::sync::Mutex<
        std::collections::VecDeque<Result<crate::domain::tenant_exit::GraphExit, DomainError>>,
    >,
    /// Panic when asked to offboard this tenant.
    pub panic_for: std::sync::Mutex<Option<Uuid>>,
    pub asked: std::sync::Mutex<Vec<(Uuid, Uuid)>>,
}

impl ScriptedOffboarding {
    pub fn answer(&self, answer: Result<crate::domain::tenant_exit::GraphExit, DomainError>) {
        self.answers.lock().unwrap().push_back(answer);
    }

    pub fn asked(&self) -> Vec<(Uuid, Uuid)> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl crate::domain::tenant_exit::GraphOffboarding for ScriptedOffboarding {
    async fn offboard(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<crate::domain::tenant_exit::GraphExit, DomainError> {
        self.asked
            .lock()
            .unwrap()
            .push((tenant_id, ctx.subject_tenant_id()));
        let panics = *self.panic_for.lock().unwrap() == Some(tenant_id);
        assert!(!panics, "graph storage's offboarding panicked");
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(crate::domain::tenant_exit::GraphExit::Done))
    }
}

/// Tenant exit as the processing identity `identity`, over `store`,
/// `statuses` and `graph`, with its events in `events`.
pub fn tenant_exit_over(
    identity: Option<Uuid>,
    store: Arc<MemoryDeletionStore>,
    statuses: Arc<dyn crate::domain::tenant_exit::TenantStatuses>,
    graph: Arc<ScriptedOffboarding>,
    events: Arc<RecordingDeletionEvents>,
) -> crate::domain::tenant_exit::TenantExit {
    let contexts: Arc<dyn crate::domain::planner::processing::ProcessingContexts> = match identity {
        Some(identity) => Arc::new(crate::infra::processing_contexts::ServiceIdentity::new(
            identity,
        )),
        None => Arc::new(NoProcessingIdentity),
    };
    crate::domain::tenant_exit::TenantExit::new(crate::domain::tenant_exit::TenantExitPorts {
        contexts,
        statuses,
        graph,
        tables: store,
        events,
    })
}

/// Tenant exit over `store` with no tenant resolver: no tenant exits.
pub fn tenant_exit_without_resolver(
    store: Arc<MemoryDeletionStore>,
) -> Arc<crate::domain::tenant_exit::TenantExit> {
    Arc::new(tenant_exit_over(
        Some(Uuid::new_v4()),
        store,
        Arc::new(NoTenantResolver),
        Arc::new(ScriptedOffboarding::default()),
        Arc::new(RecordingDeletionEvents::default()),
    ))
}

/// [`ProfileRoots`](crate::domain::deletion::ProfileRoots) that answers from
/// a script, then removed, and counts its calls and keeps the generation
/// each removed.
#[derive(Default)]
pub struct ScriptedRoots {
    pub answers: std::sync::Mutex<
        std::collections::VecDeque<Result<crate::domain::deletion::RootRemoval, DomainError>>,
    >,
    pub calls: std::sync::atomic::AtomicUsize,
    pub generations: std::sync::Mutex<Vec<u64>>,
    /// Panic at the next call, once.
    pub panic_once: std::sync::atomic::AtomicBool,
    /// How long each call takes.
    pub takes: std::sync::Mutex<std::time::Duration>,
    /// The calls running now, and the most that ever ran at once.
    pub in_flight: std::sync::atomic::AtomicUsize,
    pub most_at_once: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl crate::domain::deletion::ProfileRoots for ScriptedRoots {
    async fn remove_root(
        &self,
        _ctx: &SecurityContext,
        _key: SubjectKey,
        generation: u64,
    ) -> Result<crate::domain::deletion::RootRemoval, DomainError> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.generations.lock().unwrap().push(generation);
        assert!(
            !self.panic_once.swap(false, Ordering::SeqCst),
            "the root removal panicked"
        );
        let takes = *self.takes.lock().unwrap();
        if !takes.is_zero() {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_at_once.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(takes).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(crate::domain::deletion::RootRemoval::Removed))
    }
}

/// [`ProfileDirectory`](crate::domain::deletion::ProfileDirectory) over
/// fixed pages, keyed by the cursor each page starts at; it keeps the
/// cursors asked for.
#[derive(Default)]
pub struct FixedDirectory {
    pub pages: Vec<crate::domain::deletion::SubjectsPage>,
    pub asked: std::sync::Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl crate::domain::deletion::ProfileDirectory for FixedDirectory {
    async fn subjects(
        &self,
        _ctx: &SecurityContext,
        cursor: Option<String>,
    ) -> Result<crate::domain::deletion::SubjectsPage, DomainError> {
        self.asked.lock().unwrap().push(cursor.clone());
        let index = cursor.map_or(0, |cursor| cursor.parse::<usize>().unwrap());
        Ok(self.pages.get(index).cloned().unwrap_or_default())
    }
}

/// Keeps every Deletion event.
#[derive(Default)]
pub struct RecordingDeletionEvents {
    events: std::sync::Mutex<Vec<crate::domain::deletion::DeletionEvent>>,
}

impl RecordingDeletionEvents {
    pub fn taken(&self) -> Vec<crate::domain::deletion::DeletionEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl crate::domain::deletion::DeletionEvents for RecordingDeletionEvents {
    fn record(&self, event: crate::domain::deletion::DeletionEvent) {
        self.events.lock().unwrap().push(event);
    }
}

/// Deletion over an empty profile and in-memory stores, with `store` for
/// the erasures a test marks.
pub fn deletion_over(store: Arc<MemoryDeletionStore>) -> Arc<crate::domain::deletion::Deletion> {
    use crate::domain::deletion::{Deletion, DeletionPorts};
    let profile = MemoryProfile::empty();
    Arc::new(Deletion::new(DeletionPorts {
        writes: Arc::new(profile_writes(
            Arc::clone(&profile),
            MemoryWriter::new(profile, 0),
            Some(Uuid::new_v4()),
        )),
        roots: Arc::new(ScriptedRoots::default()),
        directory: Arc::new(FixedDirectory::default()),
        store,
        reviews: Arc::new(MemoryReviews::default()),
        review_events: Arc::new(RecordingReviewEvents::default()),
        events: Arc::new(RecordingDeletionEvents::default()),
    }))
}

/// Retention periods with no period for any tenant: everything is kept.
/// One profile generation for every subject, which a test moves on as an
/// erasure would.
#[derive(Default)]
pub struct SharedGeneration(pub std::sync::atomic::AtomicU64);

impl SharedGeneration {
    /// Move the generation on, as an erasure's finish does.
    pub fn erase(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl crate::domain::deletion::ProfileGenerations for SharedGeneration {
    async fn generation(
        &self,
        _key: crate::domain::subject_settings::SubjectKey,
    ) -> Result<u64, DomainError> {
        Ok(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// Generations no erasure moves on: every subject is in generation 0.
pub fn no_erasure() -> Arc<dyn crate::domain::deletion::ProfileGenerations> {
    Arc::new(SharedGeneration::default())
}

pub fn no_retention() -> Arc<dyn crate::domain::deletion::RetentionPeriods> {
    Arc::new(
        crate::infra::retention_periods::ConfigRetentionPeriods::new(
            crate::config::RetentionConfig::default(),
        ),
    )
}

/// The node kind "pets" the schema tests add: owned by the person, named by `name`, with a species beside it.
pub fn pets_kind() -> construct_sdk::schema_doc::NodeKindDoc {
    use construct_sdk::schema_doc::{NodeKindDoc, OwnerDoc, PropertyDoc};
    let text = |name: &str| PropertyDoc {
        name: name.to_owned(),
        required: name == "name",
        schema: serde_json::json!({ "type": "string", "minLength": 1, "maxLength": 100 }),
    };
    NodeKindDoc {
        name: "pets".to_owned(),
        description: "An animal the person keeps.".to_owned(),
        owner: OwnerDoc::Root,
        reference: false,
        single: false,
        key: "name".to_owned(),
        properties: vec![text("name"), text("species")],
    }
}

/// The change that adds [`pets_kind`].
pub fn add_pets() -> crate::domain::profile_schema::SchemaChange {
    crate::domain::profile_schema::SchemaChange::AddNodeKind { kind: pets_kind() }
}

/// Records the changes of schemas.
#[derive(Default)]
pub struct RecordingSchemaEvents {
    pub changed: std::sync::Mutex<Vec<crate::domain::schema_service::SchemaChanged>>,
    pub forgotten: std::sync::Mutex<Vec<crate::domain::schema_service::NodesForgotten>>,
}

impl crate::domain::schema_service::SchemaEvents for RecordingSchemaEvents {
    fn changed(&self, event: crate::domain::schema_service::SchemaChanged) {
        self.changed.lock().unwrap().push(event);
    }

    fn nodes_forgotten(&self, event: crate::domain::schema_service::NodesForgotten) {
        self.forgotten.lock().unwrap().push(event);
    }
}

/// A model that answers with the given answers in turn, then the last again.
pub struct Scripted(
    pub std::sync::Mutex<std::collections::VecDeque<crate::domain::model_client::ModelResponse>>,
);

#[async_trait]
impl crate::domain::model_client::ModelClient for Scripted {
    async fn complete(
        &self,
        _ctx: &SecurityContext,
        _request: &crate::domain::model_client::ModelRequest,
    ) -> Result<crate::domain::model_client::ModelResponse, crate::domain::model_client::ModelError>
    {
        let mut answers = self.0.lock().unwrap();
        Ok(if answers.len() > 1 {
            answers.pop_front().unwrap()
        } else {
            answers.front().cloned().unwrap()
        })
    }
}

/// A model answer with the usage the caps count.
pub fn answer(
    output: crate::domain::model_client::ModelOutput,
) -> crate::domain::model_client::ModelResponse {
    crate::domain::model_client::ModelResponse {
        output,
        usage: Some(crate::domain::model_client::Usage {
            input_tokens: 100,
            output_tokens: 20,
        }),
    }
}

/// Graph storage as a schema test sees it: what was registered and forgotten, an answer that refuses the
/// registration, and one that fails the removal.
#[derive(Default)]
pub struct RecordingEffects {
    pub registered:
        std::sync::Mutex<Vec<(crate::domain::subject_settings::SubjectKey, Vec<String>)>>,
    /// The people whose orphaned nodes were forgotten, one entry per call.
    pub forgotten: std::sync::Mutex<Vec<crate::domain::subject_settings::SubjectKey>>,
    pub refuse: std::sync::Mutex<Option<String>>,
    pub fail_forget: std::sync::atomic::AtomicBool,
    /// How many nodes a forget reports it removed.
    pub forgotten_nodes: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl crate::domain::profile_schema::SchemaEffects for RecordingEffects {
    async fn register(
        &self,
        key: crate::domain::subject_settings::SubjectKey,
        schema: &construct_sdk::linked_schema::Schema,
    ) -> Result<(), DomainError> {
        if let Some(reason) = self.refuse.lock().unwrap().clone() {
            return Err(DomainError::InvalidValue {
                field: "schema",
                rule: reason,
            });
        }
        self.registered.lock().unwrap().push((
            key,
            schema
                .nodes
                .iter()
                .map(|kind| kind.name.to_owned())
                .collect(),
        ));
        Ok(())
    }

    async fn forget(
        &self,
        key: crate::domain::subject_settings::SubjectKey,
    ) -> Result<usize, DomainError> {
        if self.fail_forget.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable("graph storage is down".to_owned()));
        }
        self.forgotten.lock().unwrap().push(key);
        Ok(self
            .forgotten_nodes
            .load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// A change that adds a node kind whose name and property names no other test uses, so that the process does not keep
/// them yet: what a charge for names is measured on.
pub fn add_fresh_kind() -> crate::domain::profile_schema::SchemaChange {
    use construct_sdk::schema_doc::{NodeKindDoc, OwnerDoc, PropertyDoc};
    let unique = Uuid::new_v4().simple().to_string();
    let property = |name: String| PropertyDoc {
        name,
        required: false,
        schema: serde_json::json!({ "type": "string", "maxLength": 100 }),
    };
    crate::domain::profile_schema::SchemaChange::AddNodeKind {
        kind: NodeKindDoc {
            name: format!("k{unique}"),
            description: String::new(),
            owner: OwnerDoc::Root,
            reference: false,
            single: false,
            key: format!("n{unique}"),
            properties: vec![
                property(format!("n{unique}")),
                property(format!("s{unique}")),
            ],
        },
    }
}

/// The identities of received records removed, per subject; every removal fails as unavailable while the flag is
/// set.
#[derive(Default)]
pub struct MemoryRecordIds(
    pub std::sync::Mutex<Vec<(crate::domain::subject_settings::SubjectKey, Vec<RecordKey>)>>,
    pub std::sync::atomic::AtomicBool,
);

#[async_trait]
impl RecordIdRemoval for MemoryRecordIds {
    async fn remove_ids(
        &self,
        _scope: &AccessScope,
        key: crate::domain::subject_settings::SubjectKey,
        keys: &[RecordKey],
    ) -> Result<u64, DomainError> {
        if self.1.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DomainError::Unavailable("the database is down".to_owned()));
        }
        self.0.lock().unwrap().push((key, keys.to_vec()));
        Ok(keys.len() as u64)
    }
}

/// A connector of a tenant whose one subject holds a project fact only from the connector's `msg-1` and one from its
/// `msg-1` and `msg-2`, each at version `v1`.
pub struct ForgettingConnector {
    pub tenant: Uuid,
    pub subject: Uuid,
    pub connector: Uuid,
    pub only: crate::domain::profile_read::StoredFact,
    pub also_other: crate::domain::profile_read::StoredFact,
    pub profile: Arc<MemoryProfile>,
    pub writer: Arc<MemoryWriter>,
    pub reviews: Arc<MemoryReviews>,
    pub ids: Arc<MemoryRecordIds>,
    pub events: Arc<RecordingDeletionEvents>,
}

impl ForgettingConnector {
    pub fn new() -> Self {
        let connector = Uuid::new_v4();
        let from = |provenances: &[&str]| {
            let mut fact = stored_fact(
                crate::domain::profile::Category::PROJECT,
                "project",
                serde_json::json!({ "name": "Atlas" }),
                1,
            );
            fact.sources.records = provenances
                .iter()
                .map(|provenance| SourceRecord {
                    connector: connector.to_string(),
                    provenance: (*provenance).to_owned(),
                    version: "v1".to_owned(),
                })
                .collect();
            fact
        };
        let (only, also_other) = (from(&["msg-1"]), from(&["msg-1", "msg-2"]));
        let profile = MemoryProfile::with(vec![only.clone(), also_other.clone()]);
        let writer = MemoryWriter::new(Arc::clone(&profile), 0);
        Self {
            tenant: Uuid::new_v4(),
            subject: Uuid::new_v4(),
            connector,
            only,
            also_other,
            profile,
            writer,
            reviews: Arc::default(),
            ids: Arc::default(),
            events: Arc::default(),
        }
    }

    /// The subject of the connector's records.
    pub fn key(&self) -> crate::domain::subject_settings::SubjectKey {
        crate::domain::subject_settings::SubjectKey {
            tenant_id: self.tenant,
            subject_id: self.subject,
        }
    }

    pub fn service(&self, resolver: Arc<dyn AuthZResolverApi>) -> RecordForgetService {
        self.service_over(resolver, Arc::clone(&self.writer) as _)
    }

    /// The forget over `plan_writer` in place of the connector's own writer.
    pub fn service_over(
        &self,
        resolver: Arc<dyn AuthZResolverApi>,
        plan_writer: Arc<dyn crate::domain::planner::processing::PlanWriter>,
    ) -> RecordForgetService {
        let writes = ProfileWrites::new(
            Arc::clone(&self.profile) as _,
            plan_writer,
            Arc::new(crate::infra::processing_contexts::ServiceIdentity::new(
                Uuid::new_v4(),
            )),
            2,
        );
        RecordForgetService::new(
            Arc::new(writes),
            Arc::clone(&self.reviews) as _,
            Arc::clone(&self.ids) as _,
            Arc::clone(&self.events) as _,
            PolicyEnforcer::new(resolver),
        )
    }

    pub async fn forget(
        &self,
        resolver: Arc<dyn AuthZResolverApi>,
        records: &[ForgottenRecord],
    ) -> Result<Forgotten, DomainError> {
        self.service(resolver)
            .forget(
                &context_of(self.connector, self.tenant),
                self.tenant,
                records,
            )
            .await
    }

    pub fn msg_1(&self) -> ForgottenRecord {
        ForgottenRecord {
            subject_id: self.subject,
            provenance: "msg-1".to_owned(),
            version: "v1".to_owned(),
        }
    }
}

/// A writer that fails every write, after it may have landed.
pub struct FailingWriter;

#[async_trait]
impl crate::domain::planner::processing::PlanWriter for FailingWriter {
    async fn write_by(
        &self,
        _: &SecurityContext,
        _: &Plan,
        _: tokio::time::Instant,
    ) -> Result<crate::domain::planner::processing::Written, DomainError> {
        Err(DomainError::Unavailable("graph storage is down".to_owned()))
    }
}

/// A writer that stores each plan through `inner`, then fails, as a write whose answer was lost.
pub struct LandsThenFails {
    pub inner: Arc<MemoryWriter>,
}

#[async_trait]
impl crate::domain::planner::processing::PlanWriter for LandsThenFails {
    async fn write_by(
        &self,
        ctx: &SecurityContext,
        plan: &Plan,
        _: tokio::time::Instant,
    ) -> Result<crate::domain::planner::processing::Written, DomainError> {
        self.inner.write(ctx, plan).await?;
        Err(DomainError::Unavailable("the answer was lost".to_owned()))
    }
}

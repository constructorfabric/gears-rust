use crate::domain::record_intake::RecordIntakeService;
use crate::domain::subject_settings::SubjectSettingsService;
use crate::infra::storage::record_ids_repo::SeaOrmRecordIdRepository;
use crate::infra::storage::subject_schema_repo::SeaOrmSubjectSchemaRepository;
use crate::infra::storage::subject_settings_repo::SeaOrmSubjectSettingsRepository;

/// Concrete intake service type used by the REST layer.
pub type ConcreteIntake =
    RecordIntakeService<SeaOrmRecordIdRepository, SeaOrmSubjectSettingsRepository>;

/// Concrete subject settings service used by the REST layer.
pub type ConcreteSettings = SubjectSettingsService<SeaOrmSubjectSettingsRepository>;

/// A person's profile schema service used by the REST layer.
pub type ConcreteSchema =
    crate::domain::schema_service::SchemaService<SeaOrmSubjectSchemaRepository>;

/// The profile read used by the REST layer.
pub type ConcreteProfile = crate::domain::profile_read::ProfileReadService;

/// Subject Control used by the REST layer.
pub type ConcreteSubjectControl = crate::domain::subject_control::SubjectControlService;

/// The Review Queue used by the REST layer.
pub type ConcreteReviewQueue = crate::domain::review_queue::ReviewQueueService;

/// Administrator Fact Management used by the REST layer.
pub type ConcreteAdminFacts = crate::domain::admin_facts::AdminFactsService;

/// The erasure request used by the REST layer.
pub type ConcreteErasure = crate::domain::erasure::ErasureService;

/// A connector's forget of its records, used by the REST layer.
pub type ConcreteRecordForget = crate::domain::record_forget::RecordForgetService;

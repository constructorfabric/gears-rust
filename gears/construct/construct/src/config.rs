use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::time::Duration;

use serde::Deserialize;
use uuid::Uuid;

/// Default for [`ConstructConfig::personalization_default`]: on, so a host
/// without the settings service takes records for new subjects. A deployment
/// that wants new subjects to start with personalization off sets it to false.
pub const DEFAULT_PERSONALIZATION: bool = true;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstructConfig {
    /// Whether personalization is on for a new subject, used only while the
    /// settings service gives no tenant default: no settings client in the
    /// host, or the setting not declared there.
    #[serde(default = "default_personalization")]
    pub personalization_default: bool,
    /// Connectors that are off, by connector identity: the subject id of the
    /// connector's login, as a UUID. Every other connector is on. A value that
    /// is not a UUID stops the gear from starting, so a typo cannot leave a
    /// connector on.
    #[serde(default)]
    pub connectors_off: Vec<Uuid>,
    /// Construct's processing service account: the identity Construct reads
    /// and writes the profiles in graph storage as, in every tenant. Without
    /// it the profile read answers 501, not configured, and received records
    /// are dropped. The nil UUID is refused.
    #[serde(default)]
    pub processing_identity: Option<Uuid>,
    /// The model the planner calls. Without it, received records are dropped
    /// with an event, as before the planner existed.
    #[serde(default)]
    pub model: Option<ModelConfig>,
    #[serde(default)]
    pub processing: ProcessingConfig,
    /// The admission rules of every tenant, until Construct's settings are
    /// declared in the settings service.
    #[serde(default)]
    pub admission: AdmissionConfig,
    /// How the profile read asks the platform which categories a caller may
    /// read: `one_call` (a category constraint in one policy answer) or
    /// `per_category` (one policy call per category). It has no default: a
    /// deployment with a processing identity sets it for its policy plugin,
    /// since `one_call` with a plugin that answers without a category
    /// constraint lets every category be read.
    #[serde(default)]
    pub profile_category_check: Option<CategoryCheckConfig>,
    /// The tenants' retention periods, until Construct's settings are
    /// declared in the settings service. Without one, data stays until it is
    /// deleted.
    #[serde(default, deserialize_with = "null_as_default")]
    pub retention: RetentionConfig,
    /// How erasures and the leader's deletion job run.
    #[serde(default, deserialize_with = "null_as_default")]
    pub deletion: DeletionConfig,
}

/// A section given with every key commented out is `null` in YAML; it means
/// the defaults, as a section left out does.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

impl Default for ConstructConfig {
    fn default() -> Self {
        Self {
            personalization_default: DEFAULT_PERSONALIZATION,
            connectors_off: Vec::new(),
            processing_identity: None,
            model: None,
            processing: ProcessingConfig::default(),
            admission: AdmissionConfig::default(),
            profile_category_check: None,
            retention: RetentionConfig::default(),
            deletion: DeletionConfig::default(),
        }
    }
}

/// The retention periods, in days. A tenant listed in `tenants` has its own;
/// every other has `default_days`, or none.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RetentionConfig {
    /// The period of every tenant not listed; none keeps their data until it
    /// is deleted.
    pub default_days: Option<NonZeroU32>,
    /// The period of each listed tenant, by tenant id.
    pub tenants: BTreeMap<Uuid, NonZeroU32>,
}

/// How erasures and the leader's deletion job run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DeletionConfig {
    /// How often, in seconds, the cluster leader runs the marked erasures.
    pub job_interval_secs: NonZeroU64,
    /// How often, in seconds, the cluster leader removes what is past the
    /// retention periods. Periods are counted in days, so far less often than
    /// the reruns: each run reads every profile of every swept tenant.
    pub retention_interval_secs: NonZeroU64,
}

impl Default for DeletionConfig {
    fn default() -> Self {
        Self {
            job_interval_secs: NonZeroU64::new(300).unwrap_or(NonZeroU64::MIN),
            retention_interval_secs: NonZeroU64::new(3600).unwrap_or(NonZeroU64::MIN),
        }
    }
}

/// The planner's model: an OAGW upstream with the `OpenAI` chat completions
/// API.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    /// The OAGW upstream alias, one plain path segment.
    pub upstream_alias: String,
    /// The model name the upstream expects.
    pub model: String,
    /// The limit for one model call, such as `"60s"`.
    #[serde(
        with = "toolkit_utils::humantime_serde",
        default = "default_model_timeout"
    )]
    pub timeout: Duration,
}

const fn default_model_timeout() -> Duration {
    Duration::from_secs(60)
}

/// How received records are processed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ProcessingConfig {
    /// The most records waiting; a full queue refuses a record with 503.
    pub queue_capacity: NonZeroUsize,
    /// The most records processed at once.
    pub workers: NonZeroUsize,
    /// The planner's cap on model rounds for one record.
    pub max_rounds: NonZeroU32,
    /// The planner's cap on tokens for one record.
    pub max_tokens: NonZeroU64,
    /// How many times a record is planned again after a write conflict.
    pub max_reruns: u32,
    /// How many distinct messages must say a new entity before it is shown; until then it is held as a
    /// candidate. 1 shows an entity from the first message. A step the planner is at least 0.9 sure of is
    /// stored at once; this applies to the weaker steps.
    pub promotion_signals: usize,
    /// Run processing although no sensitive-data check exists yet, so every
    /// planned value Admission lets through is stored. Off by default: a
    /// deployment opts in knowingly, and without it received records are
    /// dropped.
    pub run_without_sensitive_data_checks: bool,
}

impl Default for ProcessingConfig {
    fn default() -> Self {
        Self {
            queue_capacity: NonZeroUsize::new(256).unwrap_or(NonZeroUsize::MIN),
            workers: NonZeroUsize::new(4).unwrap_or(NonZeroUsize::MIN),
            max_rounds: NonZeroU32::new(8).unwrap_or(NonZeroU32::MIN),
            max_tokens: NonZeroU64::new(50_000).unwrap_or(NonZeroU64::MIN),
            max_reruns: 2,
            promotion_signals: crate::domain::planner::candidates::PROMOTION_SIGNALS,
            run_without_sensitive_data_checks: false,
        }
    }
}

/// The admission rules. An absent list lets every member through.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AdmissionConfig {
    /// The connectors whose records are trusted, by connector identity: the
    /// subject id of the connector's login, as a UUID.
    pub trusted_connectors: Option<Vec<Uuid>>,
    /// The lowest confidence, from 0 to 1, a model's step may carry.
    pub confidence_floor: f32,
    /// The entity kinds a plan may store, by name: the default schema's, or one a person's host adds at run time.
    pub entity_kinds: Option<Vec<String>>,
    /// The most steps one plan may hold.
    pub max_steps: usize,
    /// The longest text piece, in characters, a plan may store.
    pub max_value_chars: usize,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            trusted_connectors: None,
            confidence_floor: 0.6,
            entity_kinds: None,
            max_steps: 100,
            max_value_chars: 1000,
        }
    }
}

/// The most times a record may be planned again after a write conflict.
pub const MAX_RERUNS: u32 = 10;

/// The most signals a candidate may need before it is shown.
pub const MAX_PROMOTION_SIGNALS: usize = 10;
/// The most model rounds the planner may be capped at for one record.
pub const MAX_ROUNDS: u32 = 64;
/// The most tokens the planner may be capped at for one record.
pub const MAX_TOKENS: u64 = 1_000_000;
/// The longest one model call may be allowed to take, in seconds.
pub const MAX_MODEL_TIMEOUT: Duration = Duration::from_secs(600);
/// The most records the processing queue may hold.
pub const MAX_QUEUE_CAPACITY: usize = 100_000;
/// The most records that may be processed at once.
pub const MAX_WORKERS: usize = 256;
/// The most steps one plan may be capped at.
pub const MAX_STEPS_LIMIT: usize = 10_000;
/// The longest text piece the value cap may allow.
pub const MAX_VALUE_CHARS_LIMIT: usize = 100_000;
/// The longest retention period, in days: a hundred years.
pub const MAX_RETENTION_DAYS: u32 = 36_500;
/// The shortest and the longest interval of the deletion job, in seconds.
pub const JOB_INTERVAL_SECS: std::ops::RangeInclusive<u64> = 10..=86_400;

/// A config the gear refuses to start with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("construct config: {0}")]
pub struct InvalidConfig(pub String);

/// A [`ConstructConfig`] that passed [`ConstructConfig::validated`]. The gear
/// builds only from one, so no unchecked value reaches the pipeline; the
/// values are read through [`ValidConfig::config`], and the processing
/// identity, which needs its category check, only through
/// [`ValidConfig::identity`]: `config()` holds neither.
#[derive(Debug, Clone)]
pub struct ValidConfig {
    config: ConstructConfig,
    identity: Option<ProcessingIdentity>,
}

impl ValidConfig {
    /// The checked values.
    #[must_use]
    pub fn config(&self) -> &ConstructConfig {
        &self.config
    }

    /// The processing identity with the category check it requires, none
    /// when the deployment configures no identity.
    #[must_use]
    pub fn identity(&self) -> Option<ProcessingIdentity> {
        self.identity
    }
}

/// Construct's processing identity and the category check the profile read
/// runs with it: the two settings only work together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessingIdentity {
    pub id: Uuid,
    pub category_check: CategoryCheckConfig,
}

impl ConstructConfig {
    /// The config, once the values serde cannot check are checked: the
    /// processing and admission ranges, the entity kinds, the category check
    /// a processing identity needs, and the model's upstream alias.
    ///
    /// # Errors
    ///
    /// [`InvalidConfig`] naming the first bad value.
    pub fn validated(self) -> Result<ValidConfig, InvalidConfig> {
        self.check()?;
        let mut config = self;
        // Taken out of the values `config()` gives, so `identity()`, with its
        // category check, is the only way to the identity.
        let identity = config
            .processing_identity
            .take()
            .zip(config.profile_category_check.take())
            .map(|(id, category_check)| ProcessingIdentity { id, category_check });
        Ok(ValidConfig { config, identity })
    }

    fn check(&self) -> Result<(), InvalidConfig> {
        let processing = &self.processing;
        if processing.queue_capacity.get() > MAX_QUEUE_CAPACITY {
            return Err(InvalidConfig(format!(
                "processing.queue_capacity must be from 1 to {MAX_QUEUE_CAPACITY}, not {}",
                processing.queue_capacity
            )));
        }
        if processing.workers.get() > MAX_WORKERS {
            return Err(InvalidConfig(format!(
                "processing.workers must be from 1 to {MAX_WORKERS}, not {}",
                processing.workers
            )));
        }
        if processing.max_reruns > MAX_RERUNS {
            return Err(InvalidConfig(format!(
                "processing.max_reruns must be at most {MAX_RERUNS}, not {}",
                processing.max_reruns
            )));
        }
        if processing.promotion_signals == 0 || processing.promotion_signals > MAX_PROMOTION_SIGNALS
        {
            return Err(InvalidConfig(format!(
                "processing.promotion_signals must be from 1 to {MAX_PROMOTION_SIGNALS}, not {}",
                processing.promotion_signals
            )));
        }
        if processing.max_rounds.get() > MAX_ROUNDS {
            return Err(InvalidConfig(format!(
                "processing.max_rounds must be from 1 to {MAX_ROUNDS}, not {}",
                processing.max_rounds
            )));
        }
        if processing.max_tokens.get() > MAX_TOKENS {
            return Err(InvalidConfig(format!(
                "processing.max_tokens must be from 1 to {MAX_TOKENS}, not {}",
                processing.max_tokens
            )));
        }
        if let Some(model) = &self.model
            && (model.timeout < Duration::from_secs(1) || model.timeout > MAX_MODEL_TIMEOUT)
        {
            return Err(InvalidConfig(format!(
                "model.timeout must be from 1s to {MAX_MODEL_TIMEOUT:?}, not {:?}",
                model.timeout
            )));
        }
        if self.processing_identity == Some(Uuid::nil()) {
            return Err(InvalidConfig(
                "processing_identity must not be the nil UUID".to_owned(),
            ));
        }
        if self.processing_identity.is_some() && self.profile_category_check.is_none() {
            return Err(InvalidConfig(
                "profile_category_check must be set with a processing identity: one_call when the \
                 policy plugin answers with category constraints, per_category otherwise"
                    .to_owned(),
            ));
        }
        if self.processing_identity.is_none() && self.profile_category_check.is_some() {
            return Err(InvalidConfig(
                "profile_category_check is set without a processing identity, so profile reads \
                 would answer 501: set processing_identity too, or remove profile_category_check"
                    .to_owned(),
            ));
        }
        let admission = &self.admission;
        if let Some(unknown) = admission
            .entity_kinds
            .iter()
            .flatten()
            .find(|kind| !crate::domain::profile_schema::name_ok(kind))
        {
            // A person's host may add kinds to that person's schema at run time, so the names are checked for
            // their spelling here; a name that no schema has matches no step, so it admits nothing.
            return Err(InvalidConfig(format!(
                "admission.entity_kinds names {unknown:?}, which is not spelled as an entity kind: lower-case \
                 letters, digits and `_`, starting with a letter, at most {} characters",
                crate::domain::profile_schema::MAX_NAME
            )));
        }
        let floor = admission.confidence_floor;
        if !floor.is_finite() || !(0.0..=1.0).contains(&floor) {
            return Err(InvalidConfig(format!(
                "admission.confidence_floor must be from 0 to 1, not {floor}"
            )));
        }
        if !(1..=MAX_STEPS_LIMIT).contains(&admission.max_steps) {
            return Err(InvalidConfig(format!(
                "admission.max_steps must be from 1 to {MAX_STEPS_LIMIT}, not {}",
                admission.max_steps
            )));
        }
        if !(1..=MAX_VALUE_CHARS_LIMIT).contains(&admission.max_value_chars) {
            return Err(InvalidConfig(format!(
                "admission.max_value_chars must be from 1 to {MAX_VALUE_CHARS_LIMIT}, not {}",
                admission.max_value_chars
            )));
        }
        if let Some(model) = &self.model
            && !is_upstream_alias(&model.upstream_alias)
        {
            return Err(InvalidConfig(format!(
                "model.upstream_alias {:?} must be 1 to 63 letters, digits, `-` or `_`, starting with a letter or digit",
                model.upstream_alias
            )));
        }
        if let Some(model) = &self.model
            && !is_model_name(&model.model)
        {
            return Err(InvalidConfig(format!(
                "model.model {:?} must be 1 to {MAX_MODEL_NAME_CHARS} printable characters with no space",
                model.model
            )));
        }
        self.check_deletion()
    }

    fn check_deletion(&self) -> Result<(), InvalidConfig> {
        let retention = &self.retention;
        if let Some(days) = retention.default_days
            && days.get() > MAX_RETENTION_DAYS
        {
            return Err(InvalidConfig(format!(
                "retention.default_days must be from 1 to {MAX_RETENTION_DAYS}, not {days}"
            )));
        }
        if let Some((tenant, days)) = retention
            .tenants
            .iter()
            .find(|(_, days)| days.get() > MAX_RETENTION_DAYS)
        {
            return Err(InvalidConfig(format!(
                "retention.tenants.{tenant} must be from 1 to {MAX_RETENTION_DAYS} days, not {days}"
            )));
        }
        let deletion = &self.deletion;
        if !JOB_INTERVAL_SECS.contains(&deletion.job_interval_secs.get()) {
            return Err(InvalidConfig(format!(
                "deletion.job_interval_secs must be from {} to {}, not {}",
                JOB_INTERVAL_SECS.start(),
                JOB_INTERVAL_SECS.end(),
                deletion.job_interval_secs
            )));
        }
        if !JOB_INTERVAL_SECS.contains(&deletion.retention_interval_secs.get()) {
            return Err(InvalidConfig(format!(
                "deletion.retention_interval_secs must be from {} to {}, not {}",
                JOB_INTERVAL_SECS.start(),
                JOB_INTERVAL_SECS.end(),
                deletion.retention_interval_secs
            )));
        }
        Ok(())
    }
}

/// Whether `alias` is a plain OAGW upstream alias: 1 to 63 ASCII letters,
/// digits, `-` or `_`, starting with a letter or digit. It becomes the path of
/// every model call, so anything else is refused.
fn is_upstream_alias(alias: &str) -> bool {
    let mut chars = alias.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && alias.len() <= 63
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The longest model name the config takes.
const MAX_MODEL_NAME_CHARS: usize = 128;

/// Whether `name` is a plausible model name: 1 to [`MAX_MODEL_NAME_CHARS`]
/// printable ASCII characters with no space, such as `gpt-4o`,
/// `openai/gpt-4o` or `llama3:8b`. It is sent in every model call's body.
fn is_model_name(name: &str) -> bool {
    (1..=MAX_MODEL_NAME_CHARS).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_graphic())
}

/// The config spelling of [`crate::domain::profile_read::CategoryCheck`].
/// It has no default: a deployment picks one when it configures an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryCheckConfig {
    OneCall,
    PerCategory,
}

fn default_personalization() -> bool {
    DEFAULT_PERSONALIZATION
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::value::{Error, MapDeserializer};

    fn parse(json: serde_json::Value) -> Result<ConstructConfig, serde_json::Error> {
        serde_json::from_value(json)
    }

    #[test]
    fn an_empty_config_takes_the_defaults() {
        let config = ConstructConfig::deserialize(MapDeserializer::<_, Error>::new(
            std::iter::empty::<(&str, bool)>(),
        ))
        .expect("an empty config is valid");
        assert!(config.personalization_default);
        assert!(config.connectors_off.is_empty());
        assert!(config.processing_identity.is_none() && config.model.is_none());
        assert_eq!(config.processing.max_reruns, 2);
        assert_eq!(
            (
                config.processing.max_rounds.get(),
                config.processing.max_tokens.get()
            ),
            (8, 50_000)
        );
        assert!((config.admission.confidence_floor - 0.6).abs() < f32::EPSILON);
        assert_eq!(config.profile_category_check, None);
    }

    #[test]
    fn the_processing_keys_are_read() {
        let config = parse(serde_json::json!({
            "processing_identity": "8b0b4c4e-0000-4000-8000-000000000001",
            "model": { "upstream_alias": "llm", "model": "gpt-x" },
            "processing": { "workers": 2 },
            "admission": { "entity_kinds": ["project"], "max_steps": 10 },
            "profile_category_check": "per_category",
        }))
        .expect("known keys");
        assert!(config.processing_identity.is_some());
        let model = config.model.expect("a model");
        assert_eq!(model.timeout, Duration::from_secs(60));
        assert_eq!(config.processing.workers.get(), 2);
        assert_eq!(config.processing.queue_capacity.get(), 256);
        assert_eq!(
            config.admission.entity_kinds,
            Some(vec!["project".to_owned()])
        );
        assert_eq!(config.admission.max_steps, 10);
        assert_eq!(
            config.profile_category_check,
            Some(CategoryCheckConfig::PerCategory)
        );
    }

    fn valid(json: serde_json::Value) -> Result<(), InvalidConfig> {
        parse(json).expect("parses").validated().map(|_| ())
    }

    #[test]
    fn the_defaults_are_valid() {
        assert!(ConstructConfig::default().validated().is_ok());
    }

    #[test]
    fn a_processing_identity_needs_the_category_check_set() {
        let identity = "8b0b4c4e-0000-4000-8000-000000000001";
        assert!(valid(serde_json::json!({ "processing_identity": identity })).is_err());
        for check in ["one_call", "per_category"] {
            assert!(
                valid(serde_json::json!({
                    "processing_identity": identity,
                    "profile_category_check": check,
                }))
                .is_ok(),
                "{check}"
            );
        }
    }

    #[test]
    fn an_entity_kind_that_is_not_one_is_refused() {
        assert!(
            valid(serde_json::json!({ "admission": { "entity_kinds": ["Not A Kind"] } })).is_err()
        );
        assert!(
            valid(serde_json::json!({ "admission": { "entity_kinds": ["project", "product"] } }))
                .is_ok()
        );
    }

    #[test]
    fn an_entity_kind_a_person_may_add_at_run_time_is_allowed_by_name() {
        assert!(
            valid(serde_json::json!({ "admission": { "entity_kinds": ["project", "pets"] } }))
                .is_ok()
        );
    }

    #[test]
    fn a_confidence_floor_outside_zero_to_one_is_refused() {
        for floor in [-0.1, 1.5, 60.0] {
            assert!(
                valid(serde_json::json!({ "admission": { "confidence_floor": floor } })).is_err(),
                "{floor}"
            );
        }
        assert!(valid(serde_json::json!({ "admission": { "confidence_floor": 0.0 } })).is_ok());
        assert!(valid(serde_json::json!({ "admission": { "confidence_floor": 1.0 } })).is_ok());
    }

    #[test]
    fn caps_of_zero_or_past_their_limit_are_refused() {
        for admission in [
            serde_json::json!({ "max_steps": 0 }),
            serde_json::json!({ "max_steps": MAX_STEPS_LIMIT + 1 }),
            serde_json::json!({ "max_value_chars": 0 }),
            serde_json::json!({ "max_value_chars": MAX_VALUE_CHARS_LIMIT + 1 }),
        ] {
            assert!(
                valid(serde_json::json!({ "admission": admission })).is_err(),
                "{admission}"
            );
        }
        for processing in [
            serde_json::json!({ "queue_capacity": MAX_QUEUE_CAPACITY + 1 }),
            serde_json::json!({ "workers": MAX_WORKERS + 1 }),
            serde_json::json!({ "max_reruns": MAX_RERUNS + 1 }),
        ] {
            assert!(
                valid(serde_json::json!({ "processing": processing })).is_err(),
                "{processing}"
            );
        }
    }

    #[test]
    fn caps_at_either_end_of_their_range_are_valid() {
        for admission in [
            serde_json::json!({ "max_steps": 1 }),
            serde_json::json!({ "max_steps": MAX_STEPS_LIMIT }),
            serde_json::json!({ "max_value_chars": 1 }),
            serde_json::json!({ "max_value_chars": MAX_VALUE_CHARS_LIMIT }),
        ] {
            assert!(
                valid(serde_json::json!({ "admission": admission })).is_ok(),
                "{admission}"
            );
        }
        for processing in [
            serde_json::json!({ "queue_capacity": 1, "workers": 1, "max_reruns": 0 }),
            serde_json::json!({
                "queue_capacity": MAX_QUEUE_CAPACITY,
                "workers": MAX_WORKERS,
                "max_reruns": MAX_RERUNS,
            }),
        ] {
            assert!(
                valid(serde_json::json!({ "processing": processing })).is_ok(),
                "{processing}"
            );
        }
    }

    #[test]
    fn an_upstream_alias_that_is_not_a_plain_name_is_refused() {
        for alias in [
            "",
            "..",
            "a/b",
            "a%2Fb",
            "a\\b",
            "a b",
            "-llm",
            &"x".repeat(64),
        ] {
            let model = serde_json::json!({ "model": { "upstream_alias": alias, "model": "m" } });
            assert!(valid(model).is_err(), "{alias:?}");
        }
        for alias in ["llm_gateway-1", &"x".repeat(63)] {
            let model = serde_json::json!({ "model": { "upstream_alias": alias, "model": "m" } });
            assert!(valid(model).is_ok(), "{alias:?}");
        }
    }

    proptest::proptest! {
        #[test]
        fn a_plain_name_up_to_63_characters_is_an_alias(
            alias in "[A-Za-z0-9][A-Za-z0-9_-]{0,62}",
        ) {
            proptest::prop_assert!(is_upstream_alias(&alias));
        }

        #[test]
        fn a_name_with_any_other_character_is_not_an_alias(
            head in "[A-Za-z0-9]{1,20}",
            other in "[^A-Za-z0-9_-]",
            tail in "[A-Za-z0-9_-]{0,20}",
        ) {
            let alias = format!("{head}{other}{tail}");
            proptest::prop_assert!(!is_upstream_alias(&alias), "{:?}", alias);
        }

        #[test]
        fn a_name_past_63_characters_is_not_an_alias(alias in "[A-Za-z0-9]{64,100}") {
            proptest::prop_assert!(!is_upstream_alias(&alias));
        }
    }

    #[test]
    fn a_model_name_with_a_space_a_control_character_or_too_long_is_refused() {
        for name in ["", "gpt 4o", "gpt\n4o", "gpt\u{7f}", &"m".repeat(129)] {
            let model = serde_json::json!({ "model": { "upstream_alias": "llm", "model": name } });
            assert!(valid(model).is_err(), "{name:?}");
        }
        for name in ["gpt-4o", "openai/gpt-4o", "llama3:8b", &"m".repeat(128)] {
            let model = serde_json::json!({ "model": { "upstream_alias": "llm", "model": name } });
            assert!(valid(model).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn a_trusted_connector_that_is_not_a_uuid_is_rejected() {
        assert!(
            parse(serde_json::json!({ "admission": { "trusted_connectors": ["connector-a"] } }))
                .is_err()
        );
        let id = Uuid::new_v4();
        let config = parse(serde_json::json!({ "admission": { "trusted_connectors": [id.to_string().to_uppercase()] } }))
            .expect("a UUID in another spelling");
        assert_eq!(config.admission.trusted_connectors, Some(vec![id]));
    }

    #[test]
    fn a_processing_key_with_a_typo_or_a_zero_is_rejected() {
        assert!(parse(serde_json::json!({ "processing": { "worker": 2 } })).is_err());
        assert!(parse(serde_json::json!({ "processing": { "workers": 0 } })).is_err());
        assert!(parse(serde_json::json!({ "model": { "upstream_alias": "llm" } })).is_err());
        assert!(parse(serde_json::json!({ "processing_identity": "nobody" })).is_err());
    }

    #[test]
    fn both_keys_are_read() {
        let config = parse(serde_json::json!({
            "personalization_default": false,
            "connectors_off": ["8b0b4c4e-0000-4000-8000-000000000001"],
        }))
        .expect("known keys");
        assert!(!config.personalization_default);
        assert_eq!(config.connectors_off.len(), 1);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(
            parse(serde_json::json!({ "personalisation_default": false })).is_err(),
            "typo must not be ignored"
        );
        assert!(
            parse(serde_json::json!({ "max_text_length": 10 })).is_err(),
            "the foundation's key is gone"
        );
    }

    #[test]
    fn a_connector_that_is_not_a_uuid_is_rejected() {
        assert!(parse(serde_json::json!({ "connectors_off": ["  "] })).is_err());
        assert!(parse(serde_json::json!({ "connectors_off": ["connector-a"] })).is_err());
    }

    #[test]
    fn a_connector_in_another_spelling_is_the_same_connector() {
        let id = Uuid::new_v4();
        let upper = id.to_string().to_uppercase();
        let config = parse(serde_json::json!({ "connectors_off": [upper] })).expect("a UUID");
        assert_eq!(config.connectors_off, vec![id]);
    }

    #[test]
    fn the_model_spend_caps_are_bounded_at_both_ends() {
        for (json, ok) in [
            (
                serde_json::json!({ "processing": { "max_rounds": MAX_ROUNDS } }),
                true,
            ),
            (
                serde_json::json!({ "processing": { "max_rounds": MAX_ROUNDS + 1 } }),
                false,
            ),
            (
                serde_json::json!({ "processing": { "max_tokens": MAX_TOKENS } }),
                true,
            ),
            (
                serde_json::json!({ "processing": { "max_tokens": MAX_TOKENS + 1 } }),
                false,
            ),
            (
                serde_json::json!({ "model": { "upstream_alias": "llm", "model": "m", "timeout": "10m" } }),
                true,
            ),
            (
                serde_json::json!({ "model": { "upstream_alias": "llm", "model": "m", "timeout": "10m 1s" } }),
                false,
            ),
            (
                serde_json::json!({ "model": { "upstream_alias": "llm", "model": "m", "timeout": "500ms" } }),
                false,
            ),
        ] {
            assert_eq!(valid(json.clone()).is_ok(), ok, "{json}");
        }
    }

    #[test]
    fn a_nil_processing_identity_is_refused() {
        let nil = serde_json::json!({
            "processing_identity": Uuid::nil(),
            "profile_category_check": "per_category",
        });

        let refused = valid(nil).unwrap_err();

        assert!(refused.0.contains("nil"), "{refused}");
    }

    #[test]
    fn the_identity_comes_with_its_category_check_or_not_at_all() {
        let id = Uuid::new_v4();
        let with = parse(serde_json::json!({
            "processing_identity": id,
            "profile_category_check": "one_call",
        }))
        .unwrap()
        .validated()
        .unwrap();
        let neither = parse(serde_json::json!({})).unwrap().validated().unwrap();
        let without = parse(serde_json::json!({ "profile_category_check": "one_call" }))
            .unwrap()
            .validated();

        assert_eq!(
            with.identity(),
            Some(ProcessingIdentity {
                id,
                category_check: CategoryCheckConfig::OneCall,
            })
        );
        assert_eq!(neither.identity(), None);
        let Err(InvalidConfig(message)) = without else {
            panic!("a category check without an identity is refused");
        };
        assert!(message.contains("processing_identity"), "{message}");
    }

    #[test]
    fn retention_keeps_data_by_default_and_the_job_runs_every_five_minutes() {
        let config = ConstructConfig::default();
        assert_eq!(config.retention.default_days, None);
        assert!(config.retention.tenants.is_empty());
        assert_eq!(config.deletion.job_interval_secs.get(), 300);
        assert_eq!(config.deletion.retention_interval_secs.get(), 3600);
    }

    #[test]
    fn a_retention_or_deletion_section_without_a_key_takes_the_defaults() {
        for section in [serde_json::Value::Null, serde_json::json!({})] {
            let config = parse(serde_json::json!({
                "retention": section.clone(),
                "deletion": section.clone(),
            }))
            .unwrap_or_else(|err| panic!("{section}: {err}"));
            assert_eq!(config.retention.default_days, None, "{section}");
            assert!(config.retention.tenants.is_empty(), "{section}");
            assert_eq!(config.deletion.job_interval_secs.get(), 300, "{section}");
        }
    }

    #[test]
    fn the_retention_and_deletion_keys_are_read() {
        let tenant = "8b0b4c4e-0000-4000-8000-000000000002";
        let config = parse(serde_json::json!({
            "retention": { "default_days": 365, "tenants": { tenant: 30 } },
            "deletion": { "job_interval_secs": 60, "retention_interval_secs": 7200 },
        }))
        .expect("known keys");
        assert_eq!(
            config.retention.default_days.map(NonZeroU32::get),
            Some(365)
        );
        assert_eq!(
            config
                .retention
                .tenants
                .get(&Uuid::parse_str(tenant).unwrap())
                .map(|days| days.get()),
            Some(30)
        );
        assert_eq!(config.deletion.job_interval_secs.get(), 60);
        assert_eq!(config.deletion.retention_interval_secs.get(), 7200);
    }

    #[test]
    fn a_retention_or_deletion_value_out_of_range_is_refused() {
        let tenant = "8b0b4c4e-0000-4000-8000-000000000002";
        for (json, names) in [
            (
                serde_json::json!({ "retention": { "default_days": 36_501 } }),
                "retention.default_days",
            ),
            (
                serde_json::json!({ "retention": { "tenants": { tenant: 36_501 } } }),
                "retention.tenants",
            ),
            (
                serde_json::json!({ "deletion": { "job_interval_secs": 9 } }),
                "deletion.job_interval_secs",
            ),
            (
                serde_json::json!({ "deletion": { "retention_interval_secs": 86_401 } }),
                "deletion.retention_interval_secs",
            ),
        ] {
            let err = valid(json).expect_err(names);
            assert!(err.0.contains(names), "{err}");
        }
        let err = valid(serde_json::json!({ "deletion": { "job_interval_secs": 86_401 } }))
            .expect_err("above the longest interval");
        assert!(err.0.contains("deletion.job_interval_secs"), "{err}");
        for json in [
            serde_json::json!({ "retention": { "default_days": 36_500 } }),
            serde_json::json!({ "retention": { "tenants": { tenant: 36_500 } } }),
            serde_json::json!({ "deletion": { "job_interval_secs": 10 } }),
            serde_json::json!({ "deletion": { "job_interval_secs": 86_400 } }),
        ] {
            valid(json.clone()).unwrap_or_else(|err| panic!("{json} is valid: {err}"));
        }
        assert!(
            parse(serde_json::json!({ "retention": { "default_days": 0 } })).is_err(),
            "a period of no days is no period"
        );
        assert!(
            parse(serde_json::json!({ "retention": { "tenants": { "acme": 30 } } })).is_err(),
            "a tenant is named by its id"
        );
    }
}

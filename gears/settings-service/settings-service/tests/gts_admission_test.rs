#![allow(
    clippy::expect_used,
    reason = "the fixture and its helpers are plain functions, which \
              `allow-expect-in-tests` does not reach; a failed expectation \
              there is the test failing"
)]
//! The gear's whole publication manifest, admitted by the real types registry.
//!
//! The production registry gear runs under `HostRuntime` over a `SQLite` file
//! (migration, init, seed), and a fixture gear that depends on it publishes
//! the Settings manifest from its `init` through the gear's own publication
//! descriptor: the setting-type base, the resource-type stubs, the
//! value-type catalogue, the permission catalogue and the gear's two broker
//! topics with their event types. A double of the registry accepts any
//! document; this is the registry's validator saying yes to each.
//!
//! A third fixture reads the admitted registry the way the Event Broker's
//! specification refresh does — the instances of the topic base and the type
//! schemas under the event base, through the platform API — and finds both
//! topics and both event types there, each type on its own topic and allowing
//! the activation subject type.
//!
//! A second fixture publishes a setting declared by its own type, as an owning
//! gear does, and reads it back through this gear's registry adapter: the
//! registry checks the type's traits against the base's vocabulary and fills
//! the defaults in, and that is what the service declares the setting from.
//! It also pins what the design rests on in the registry's own rules: a value
//! that is no object is refused, and both a setting's value and the base's
//! vocabulary grow by a revision under the same identifier.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cf_gears_settings_service::SettingsService;
use cf_gears_settings_service::domain::contribution::PublishedSettings as _;
use cf_gears_settings_service::domain::contribution::SettingTypeRegistrar as _;
use cf_gears_settings_service::domain::error::DomainError;
use cf_gears_settings_service::domain::validation::{TypeReader, TypeValidator as _};
use cf_gears_settings_service::infra::process_published_settings::{
    Divergence, ProcessPublishedSettings, PublishedTypeWatch,
};
use cf_gears_settings_service::infra::published_settings::RegistryPublishedSettings;
use cf_gears_settings_service::infra::registry_types::RegistryTypes;
use cf_gears_settings_service::infra::setting_type_registrar::{
    TypesRegistryRegistrar, setting_type_schema,
};
use cf_gears_settings_service::infra::type_validator::GtsTypeValidator;
use serde_json::{Value, json};
use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use toolkit::GearCtx;
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::contracts::{DatabaseCapability, Gear, RunnableCapability, SystemCapability};
use toolkit::gts_publication::{GtsPublicationCapability as _, PreparedGtsPublication};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit_security::PlatformSecurityContext;
use types_registry::gear::TypesRegistryGear;
use types_registry_sdk::{
    AdmissionFailure, AdmissionFailureReason, BatchGetEntitiesRequest, BatchGetItem, EntityField,
    EntityKey, EntityLookup, FieldSelection, Origin, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt as _, Projection, PublisherContext, ReconcileOptions,
    ReconcileOutcome, ReconcileReport,
};

const REGISTRY: &str = "types-registry";
const SETTINGS: &str = "settings-service";
const PUBLISHER: &str = "settings-publisher";

struct Config(HashMap<String, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

/// Every manifest document as the registry holds it: its resource version,
/// after checking the stored content is the published one.
async fn stored_versions(
    ctx: &GearCtx,
    documents: &[(gts::GtsId, Value)],
) -> Result<Vec<u64>, String> {
    let platform = ctx
        .client_hub()
        .get::<dyn PlatformTypesRegistryApi>()
        .map_err(|e| format!("resolve the platform API: {e}"))?;
    let request = BatchGetEntitiesRequest {
        items: documents
            .iter()
            .map(|(id, _)| BatchGetItem::from(EntityKey::GtsId(id.clone())))
            .collect(),
        projection: Projection::Select(FieldSelection::with(&[
            EntityField::Content,
            EntityField::Origin,
        ])),
        fresh: true,
    };
    let mut answers = platform
        .batch_get_entities(&PlatformSecurityContext::outbound_marker(), request)
        .await
        .map_err(|e| format!("batch read: {e}"))?;
    let mut versions = Vec::with_capacity(documents.len());
    for (id, content) in documents {
        match answers.0.remove(&EntityKey::GtsId(id.clone())) {
            Some(EntityLookup::Found { entity, .. })
                if entity.content.as_ref() == Some(content) =>
            {
                let Some(Origin::Managed {
                    resource_version, ..
                }) = entity.origin
                else {
                    return Err(format!("{id}: no managed origin"));
                };
                versions.push(resource_version);
            }
            other => return Err(format!("{id} is not stored as published: {other:?}")),
        }
    }
    Ok(versions)
}

/// Publishes the Settings manifest twice from its `init`, as the runtime does
/// for the gear at two successive starts, and reports how many documents the
/// registry holds.
struct Publisher(mpsc::UnboundedSender<Result<usize, String>>);

impl Publisher {
    async fn publish_twice(ctx: &GearCtx) -> Result<usize, String> {
        let publication = PreparedGtsPublication::prepare(
            SettingsService::default().descriptor(),
            ctx.config_provider(),
            &ctx.client_hub(),
        )
        .map_err(|e| format!("prepare: {e:#}"))?;
        let documents = publication.gts_manifest().documents().to_vec();
        let deliver = || async {
            publication
                .publish(ctx.cancellation_token(), Arc::new(|_: &str| {}))
                .await
                .map_err(|e| format!("publish: {e:#}"))
        };
        deliver().await?;
        let first = stored_versions(ctx, &documents).await?;
        deliver().await?;
        let second = stored_versions(ctx, &documents).await?;
        if first != second {
            return Err(format!(
                "a repeat delivery wrote: {first:?} then {second:?}"
            ));
        }
        Ok(documents.len())
    }
}

#[async_trait]
impl Gear for Publisher {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let report = Self::publish_twice(ctx).await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

/// Boot the production registry under `HostRuntime` with one fixture gear that
/// depends on it, and hand back what the fixture reported from its `init`.
async fn under_the_real_registry<T: Send + 'static>(
    fixture: impl FnOnce(mpsc::UnboundedSender<Result<T, String>>) -> Arc<dyn Gear>,
) -> Result<T, String> {
    under_a_registry_admitting(json!({}), fixture).await
}

/// As [`under_the_real_registry`], under a `registration_policy` of the
/// deployment's: vendor `cf` is admitted everywhere without one, any other
/// vendor nowhere.
async fn under_a_registry_admitting<T: Send + 'static>(
    registration_policy: Value,
    fixture: impl FnOnce(mpsc::UnboundedSender<Result<T, String>>) -> Arc<dyn Gear>,
) -> Result<T, String> {
    let dir = std::env::temp_dir().join(format!("settings-gts-admission-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    // The raw path: gear config takes no percent-escapes, unlike `sqlite_file_dsn`.
    let registry_db = dir.join("registry.db");
    let registry_entry = json!({
        "config": { "registration_policy": registration_policy },
        "database": {
            "engine": "sqlite",
            "path": std::path::absolute(&registry_db)
                .expect("absolute SQLite test path")
                .to_str()
                .expect("SQLite test path is UTF-8")
                .to_owned(),
            "pool": { "max_conns": 4 },
        },
    });
    let figment = figment::Figment::new().merge(figment::providers::Serialized::defaults(
        json!({ "gears": { REGISTRY: registry_entry.clone() } }),
    ));
    let db_manager = Arc::new(
        toolkit_db::DbManager::from_figment(figment, dir.clone()).expect("database manager"),
    );

    // The registry as `#[toolkit::gear]` registers it, minus REST.
    let mut builder = RegistryBuilder::default();
    let lifecycle = Arc::new(TypesRegistryGear::default().into_gear());
    let gear = lifecycle.inner_arc();
    builder.register_core_with_meta(REGISTRY, &[], gear.clone() as Arc<dyn Gear>);
    builder.register_db_with_meta(REGISTRY, gear.clone() as Arc<dyn DatabaseCapability>);
    builder.register_system_with_meta(REGISTRY, gear as Arc<dyn SystemCapability>);
    builder.register_stateful_with_meta(
        REGISTRY,
        Arc::clone(&lifecycle) as Arc<dyn RunnableCapability>,
    );
    let (reports, mut received) = mpsc::unbounded_channel();
    builder.register_core_with_meta(PUBLISHER, &[REGISTRY], fixture(reports));

    let cancel = CancellationToken::new();
    let config = Config(HashMap::from([
        (REGISTRY.to_owned(), registry_entry),
        (SETTINGS.to_owned(), json!({ "config": {} })),
        (PUBLISHER.to_owned(), json!({ "config": {} })),
    ]));
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().expect("registry"),
        Arc::new(config),
        DbOptions::Manager(db_manager),
        Arc::new(ClientHub::default()),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    );
    let mut host = tokio::spawn(runtime.run_gear_phases());
    let report = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            report = received.recv() => report,
            boot = &mut host => panic!("the host ended before the fixture ran: {boot:?}"),
        }
    })
    .await
    .expect("the fixture reports within the timeout");
    cancel.cancel();
    drop(host.await);
    drop(std::fs::remove_dir_all(&dir));
    report.expect("the fixture ran")
}

#[tokio::test]
async fn the_real_registry_admits_the_whole_manifest_and_a_repeat_is_a_no_op() {
    let published =
        under_the_real_registry(|reports| Arc::new(Publisher(reports)) as Arc<dyn Gear>)
            .await
            .expect("every document is admitted");
    // The two setting bases, the resource-type stubs, the activation subject
    // type, the value-type catalogue, one permission per enforced pair, the
    // two signal topics with their two event types, and the events topic with
    // its seven domain event types.
    assert_eq!(
        published,
        2 + 3 + 1 + settings_service_sdk::catalogue::CATALOGUE.len() + 12 + 4 + 8
    );
}

/// What the broker's specification refresh finds in the registry: each topic
/// instance with its `description`, each event type with its effective traits.
struct BrokerView {
    topics: Vec<(String, Option<String>)>,
    event_types: Vec<(String, Value)>,
}

/// Publishes the Settings manifest from its `init`, then lists the registry
/// as the broker's `bulk_load` does: the instances matching the topic base
/// and the type schemas matching the event base, through the platform API.
struct BrokerListing(mpsc::UnboundedSender<Result<BrokerView, String>>);

impl BrokerListing {
    async fn list(ctx: &GearCtx) -> Result<BrokerView, String> {
        use event_broker_sdk::gts::{EventV1, TopicV1};
        use gts::GtsSchema as _;
        use types_registry_sdk::{GtsIdPattern, ListEntitiesRequest};

        let publication = PreparedGtsPublication::prepare(
            SettingsService::default().descriptor(),
            ctx.config_provider(),
            &ctx.client_hub(),
        )
        .map_err(|e| format!("prepare: {e:#}"))?;
        publication
            .publish(ctx.cancellation_token(), Arc::new(|_: &str| {}))
            .await
            .map_err(|e| format!("publish: {e:#}"))?;
        let platform = ctx
            .client_hub()
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| format!("resolve the platform API: {e}"))?;
        let marker = PlatformSecurityContext::outbound_marker();
        let matching = |base: &str| {
            GtsIdPattern::try_new(&format!("{base}*"))
                .map(ListEntitiesRequest::matching)
                .map_err(|e| format!("`{base}*`: {e}"))
        };
        let topics = platform
            .list_instances(&marker, matching(TopicV1::TYPE_ID)?)
            .await
            .map_err(|e| format!("list the topics: {e}"))?
            .into_iter()
            .map(|topic| {
                let description = topic
                    .content
                    .as_ref()
                    .and_then(|content| content.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                (topic.id.as_ref().to_owned(), description)
            })
            .collect();
        let event_types = platform
            .list_type_schemas(&marker, matching(EventV1::<()>::TYPE_ID)?)
            .await
            .map_err(|e| format!("list the event types: {e}"))?
            .into_iter()
            .map(|schema| {
                (
                    schema.type_id.as_ref().to_owned(),
                    schema.effective_traits.unwrap_or(Value::Null),
                )
            })
            .collect();
        Ok(BrokerView {
            topics,
            event_types,
        })
    }
}

#[async_trait]
impl Gear for BrokerListing {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let report = Self::list(ctx).await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

#[tokio::test]
async fn the_broker_finds_both_topics_and_both_event_types_once_the_manifest_is_admitted() {
    use settings_service_sdk::gts::{
        ACTIVATION_SUBJECT_TYPE, ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
        CHANGE_NOTIFICATION_EVENT_TYPE,
    };

    let view = under_the_real_registry(|reports| Arc::new(BrokerListing(reports)) as Arc<dyn Gear>)
        .await
        .expect("the manifest is admitted and the registry lists");
    for topic in [CACHE_TOPIC_ID, ACTIVATION_TOPIC_ID] {
        let description = view
            .topics
            .iter()
            .find(|(id, _)| id == topic)
            .unwrap_or_else(|| panic!("`{topic}` is listed under the topic base"))
            .1
            .as_deref();
        assert!(
            description.is_some_and(|d| !d.is_empty()),
            "`{topic}` carries the description the broker projects"
        );
    }
    for (event_type, topic) in [
        (CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID),
        (CHANGE_NOTIFICATION_EVENT_TYPE, ACTIVATION_TOPIC_ID),
    ] {
        let traits = &view
            .event_types
            .iter()
            .find(|(id, _)| id == event_type)
            .unwrap_or_else(|| panic!("`{event_type}` is listed under the event base"))
            .1;
        assert_eq!(traits["topic"], topic, "`{event_type}` names its topic");
        assert_eq!(
            traits["allowed_subject_types"],
            json!([ACTIVATION_SUBJECT_TYPE]),
            "`{event_type}` allows the activation subject type"
        );
    }
}

#[tokio::test]
async fn the_broker_finds_the_events_topic_and_the_seven_domain_event_types() {
    use settings_service_sdk::gts::{
        DECLARATION_REACTIVATED_EVENT_TYPE, DECLARATION_REGISTERED_EVENT_TYPE,
        DECLARATION_RETIRED_EVENT_TYPE, DECLARATION_SCHEMA, DECLARATION_UPDATED_EVENT_TYPE,
        EVENTS_TOPIC_ID, SECRET_USED_EVENT_TYPE, VALUE_CHANGE_FAILED_EVENT_TYPE,
        VALUE_CHANGED_EVENT_TYPE,
    };

    let view = under_the_real_registry(|reports| Arc::new(BrokerListing(reports)) as Arc<dyn Gear>)
        .await
        .expect("the manifest is admitted and the registry lists");
    let description = view
        .topics
        .iter()
        .find(|(id, _)| id == EVENTS_TOPIC_ID)
        .unwrap_or_else(|| panic!("`{EVENTS_TOPIC_ID}` is listed under the topic base"))
        .1
        .as_deref();
    assert!(description.is_some_and(|d| !d.is_empty()));
    for event_type in [
        VALUE_CHANGED_EVENT_TYPE,
        VALUE_CHANGE_FAILED_EVENT_TYPE,
        DECLARATION_REGISTERED_EVENT_TYPE,
        DECLARATION_UPDATED_EVENT_TYPE,
        DECLARATION_RETIRED_EVENT_TYPE,
        DECLARATION_REACTIVATED_EVENT_TYPE,
        SECRET_USED_EVENT_TYPE,
    ] {
        let traits = &view
            .event_types
            .iter()
            .find(|(id, _)| id == event_type)
            .unwrap_or_else(|| panic!("`{event_type}` is listed under the event base"))
            .1;
        assert_eq!(
            traits["topic"], EVENTS_TOPIC_ID,
            "`{event_type}` names its topic"
        );
        assert_eq!(
            traits["allowed_subject_types"],
            json!([DECLARATION_SCHEMA]),
            "`{event_type}` allows the declaration type as its subject"
        );
    }
}

const TIMING: &str = "cf.bss.pricing.default_timing.v1~";

fn timing_value() -> Value {
    json!({
        "type": "object",
        "required": ["timing"],
        "properties": {
            "timing": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
        },
        "additionalProperties": false
    })
}

fn local() -> Value {
    json!({ "scope_class": "local", "data_classification": "public" })
}

/// A setting type as its owning gear authors it: `value` is the schema of its
/// value, `traits` its own.
fn setting_type(derived: &str, value: &Value, traits: &Value) -> (gts::GtsId, Value) {
    let id = format!("{SETTING_TYPE_BASE_V2}{derived}");
    let document = json!({
        "$id": format!("gts://{id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Default billing timing",
        "description": "Whether a charge is billed in advance or in arrears.",
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }],
        "properties": { "value": value },
        "x-gts-traits": traits
    });
    (gts::GtsId::try_new(&id).expect("a GTS id"), document)
}

/// The registry's decision on one document.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Admitted,
    Refused(AdmissionFailureReason),
}

/// What the service reads of a setting its gear declared by publishing a type.
#[derive(Debug)]
struct Declared {
    /// The listed types under the published-setting base that are settings.
    listed: Vec<String>,
    /// The traits the registry answers for the published type.
    traits: Value,
    /// The default of the type's one field, as the authored document carries it.
    default: Option<Value>,
    /// Whether a value of the type passes, and where two others are refused.
    accepted: bool,
    refused_at: Vec<String>,
    bare_refused_at: Vec<String>,
    /// How the registry answered each type that breaks the base: its name and
    /// its decision.
    broken: Vec<(String, Verdict)>,
    /// How the registry answered each change under an identifier it holds: its
    /// name and the registry's decision.
    revisions: Vec<(String, Verdict)>,
}

/// Publishes the Settings manifest and then, as an owning gear would, one
/// setting type derived from the published-setting base.
struct SettingOwner(mpsc::UnboundedSender<Result<Declared, String>>);

impl SettingOwner {
    async fn submit_as(
        ctx: &GearCtx,
        publisher: &str,
        documents: &[(gts::GtsId, Value)],
    ) -> Result<(), String> {
        let platform = ctx
            .client_hub()
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| format!("resolve the platform API: {e}"))?;
        let publisher = PublisherContext {
            name: publisher.to_owned(),
            version: "1.0.0".parse().map_err(|e| format!("version: {e}"))?,
        };
        platform
            .reconcile_entities_and_await(
                &PlatformSecurityContext::outbound_marker(),
                &publisher,
                documents,
                &ReconcileOptions::default(),
                ctx.cancellation_token(),
            )
            .await
            .map(|_| ())
            .map_err(|e| format!("{e}"))
    }

    async fn submit(ctx: &GearCtx, documents: &[(gts::GtsId, Value)]) -> Result<(), String> {
        Self::submit_as(ctx, "bss-pricing", documents).await
    }

    /// The registry's decision on `document`: admitted, or refused with the
    /// reason it records for this very identifier. Anything else — an outcome
    /// still pending, a refusal of another identifier, an error that carries
    /// no report or no decodable reason — is not an answer, and fails.
    async fn verdict_as(
        ctx: &GearCtx,
        publisher: &str,
        document: (gts::GtsId, Value),
    ) -> Result<Verdict, String> {
        let platform = ctx
            .client_hub()
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| format!("resolve the platform API: {e}"))?;
        let publisher = PublisherContext {
            name: publisher.to_owned(),
            version: "1.0.0".parse().map_err(|e| format!("version: {e}"))?,
        };
        let id = document.0.clone();
        let Err(error) = platform
            .reconcile_entities_and_await(
                &PlatformSecurityContext::outbound_marker(),
                &publisher,
                &[document],
                &ReconcileOptions::default(),
                ctx.cancellation_token(),
            )
            .await
        else {
            return Ok(Verdict::Admitted);
        };
        let report = ReconcileReport::from_canonical(&error)
            .ok_or_else(|| format!("{id}: no reconciliation report in: {error}"))?;
        match report.outcomes.get(&id) {
            Some(ReconcileOutcome::Rejected(refusal)) => AdmissionFailure::from_canonical(refusal)
                .map(|failure| Verdict::Refused(failure.reason))
                .ok_or_else(|| format!("{id}: a refusal with no admission failure: {refusal}")),
            other => Err(format!("{id}: not decided by the registry: {other:?}")),
        }
    }

    async fn verdict(ctx: &GearCtx, document: (gts::GtsId, Value)) -> Result<Verdict, String> {
        Self::verdict_as(ctx, "bss-pricing", document).await
    }

    async fn declare(ctx: &GearCtx) -> Result<Declared, String> {
        PreparedGtsPublication::prepare(
            SettingsService::default().descriptor(),
            ctx.config_provider(),
            &ctx.client_hub(),
        )
        .map_err(|e| format!("prepare: {e:#}"))?
        .publish(ctx.cancellation_token(), Arc::new(|_: &str| {}))
        .await
        .map_err(|e| format!("publish: {e:#}"))?;

        Self::submit(ctx, &[setting_type(TIMING, &timing_value(), &local())]).await?;
        // Each breaks the base in one way; the registry, not this service, is
        // what turns it away.
        let mut broken = Vec::new();
        for (name, derived, value, traits) in [
            (
                "no scope class",
                "cf.bss.pricing.no_scope.v1~",
                timing_value(),
                json!({ "data_classification": "public" }),
            ),
            (
                "no classification",
                "cf.bss.pricing.no_class.v1~",
                timing_value(),
                json!({ "scope_class": "local" }),
            ),
            (
                "an unknown scope class",
                "cf.bss.pricing.bad_scope.v1~",
                timing_value(),
                json!({ "scope_class": "regional", "data_classification": "public" }),
            ),
            (
                "a trait outside the vocabulary",
                "cf.bss.pricing.stray_trait.v1~",
                timing_value(),
                json!({ "scope_class": "local", "data_classification": "public", "colour": "red" }),
            ),
            (
                "a trait of a catalogue value type",
                "cf.bss.pricing.value_trait.v1~",
                timing_value(),
                json!({ "scope_class": "local", "data_classification": "public", "multiline": true }),
            ),
            (
                "a value that is a bare text",
                "cf.bss.pricing.bare_text.v1~",
                json!({ "type": "string", "default": "advance" }),
                local(),
            ),
            (
                "a value that is a bare list",
                "cf.bss.pricing.bare_list.v1~",
                json!({ "type": "array", "items": { "type": "string" }, "default": [] }),
                local(),
            ),
        ] {
            let admitted = Self::verdict(ctx, setting_type(derived, &value, &traits)).await?;
            broken.push((name.to_owned(), admitted));
        }

        // What a published type and the published base may become under the
        // identifier they have.
        let mut revisions = Vec::new();
        let mut wider = timing_value();
        wider["properties"]["note"] = json!({ "type": "string" });
        let admitted = Self::verdict(ctx, setting_type(TIMING, &wider, &local())).await?;
        revisions.push(("a setting gains an optional field".to_owned(), admitted));
        let mut narrower = wider.clone();
        narrower["required"] = json!(["timing", "note"]);
        let admitted = Self::verdict(ctx, setting_type(TIMING, &narrower, &local())).await?;
        revisions.push(("a setting gains a required field".to_owned(), admitted));

        let base = gts::GtsId::try_new(SETTING_TYPE_BASE_V2).map_err(|e| format!("{e}"))?;
        let mut grown = settings_service_sdk::gts::setting_type_base_v2_schema();
        grown["x-gts-traits-schema"]["properties"]["review_period_days"] =
            json!({ "type": "integer", "default": 0 });
        let admitted = Self::verdict_as(ctx, SETTINGS, (base.clone(), grown.clone())).await?;
        revisions.push(("the base gains an optional trait".to_owned(), admitted));
        let admitted = Self::verdict(ctx, setting_type(
                "cf.bss.pricing.reviewed.v1~",
                &timing_value(),
                &json!({ "scope_class": "local", "data_classification": "public", "review_period_days": 30 }),
            )).await?;
        revisions.push(("a setting states the new trait".to_owned(), admitted));
        let mut demanding = grown;
        demanding["x-gts-traits-schema"]["required"] =
            json!(["scope_class", "data_classification", "review_period_days"]);
        let admitted = Self::verdict_as(ctx, SETTINGS, (base, demanding)).await?;
        revisions.push(("the base gains a required trait".to_owned(), admitted));

        let adapter = Arc::new(RegistryPublishedSettings::new(ctx.client_hub()));
        let key = format!("{SETTING_TYPE_BASE_V2}{TIMING}");
        let settings: Vec<_> = adapter
            .list()
            .await
            .map_err(|e| format!("list: {e:?}"))?
            .into_iter()
            .filter(|listed| settings_service_sdk::SettingKey::parse(&listed.type_id).is_ok())
            .collect();
        let timing = settings
            .iter()
            .find(|listed| listed.type_id == key)
            .ok_or_else(|| format!("`{key}` is not listed"))?;

        // The value check as the service runs it: over the same adapter, the
        // call-declared types left to the registry's own contracts.
        let validator = GtsTypeValidator::new(RegistryTypes::new(ctx.client_hub()))
            .with_published_types(Arc::clone(&adapter) as _);
        let fields_of =
            |result: cf_gears_settings_service::domain::validation::ValidationResult| {
                result
                    .violations
                    .into_iter()
                    .map(|violation| violation.field)
                    .collect::<Vec<_>>()
            };
        let accepted = validator
            .validate_value(
                TypeReader::Service,
                &key,
                &json!({ "timing": "arrears", "note": "x" }),
            )
            .await
            .map_err(|e| format!("validate: {e:?}"))?
            .is_accepted();
        let refused_at = fields_of(
            validator
                .validate_value(TypeReader::Service, &key, &json!({ "timing": "weekly" }))
                .await
                .map_err(|e| format!("validate: {e:?}"))?,
        );
        let bare_refused_at = fields_of(
            validator
                .validate_value(TypeReader::Service, &key, &json!("arrears"))
                .await
                .map_err(|e| format!("validate: {e:?}"))?,
        );

        Ok(Declared {
            listed: settings.iter().map(|l| l.type_id.clone()).collect(),
            traits: timing.effective_traits.clone(),
            default: timing
                .content
                .pointer("/properties/value/properties/timing/default")
                .cloned(),
            accepted,
            refused_at,
            bare_refused_at,
            broken,
            revisions,
        })
    }
}

#[async_trait]
impl Gear for SettingOwner {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let report = Self::declare(ctx).await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

#[tokio::test]
async fn a_setting_type_is_admitted_against_the_base_and_read_back_with_its_defaults() {
    let declared =
        under_the_real_registry(|reports| Arc::new(SettingOwner(reports)) as Arc<dyn Gear>)
            .await
            .expect("the setting type is published and read back");

    assert_eq!(
        declared.listed,
        [
            format!("{SETTING_TYPE_BASE_V2}{TIMING}"),
            format!("{SETTING_TYPE_BASE_V2}cf.bss.pricing.reviewed.v1~"),
        ],
        "the admitted setting types, and none of the refused ones"
    );
    // Each type that breaks the base is refused by the registry's schema
    // check, and by nothing else: a pending outcome or a refusal for another
    // reason would not show that the vocabulary is what turned it away.
    for (name, verdict) in &declared.broken {
        assert_eq!(
            verdict,
            &Verdict::Refused(AdmissionFailureReason::InvalidSchema),
            "the registry's decision on a type with {name}"
        );
    }
    // What a setting and the base may become under the identifier they have:
    // growing by an optional field or trait is admitted, and the revision that
    // makes either required is refused as incompatible with the one before it.
    let revisions: Vec<_> = declared
        .revisions
        .iter()
        .map(|(name, verdict)| (name.as_str(), verdict.clone()))
        .collect();
    assert_eq!(
        revisions,
        [
            ("a setting gains an optional field", Verdict::Admitted),
            (
                "a setting gains a required field",
                Verdict::Refused(AdmissionFailureReason::IncompatibleWithBaseline)
            ),
            ("the base gains an optional trait", Verdict::Admitted),
            ("a setting states the new trait", Verdict::Admitted),
            (
                "the base gains a required trait",
                Verdict::Refused(AdmissionFailureReason::IncompatibleWithBaseline)
            ),
        ]
    );
    // What the gear stated, and the base's defaults for what it did not.
    assert_eq!(declared.traits["scope_class"], json!("local"));
    assert_eq!(declared.traits["data_classification"], json!("public"));
    assert_eq!(declared.traits["mode"], json!("standard"));
    assert_eq!(declared.traits["requires_step_up"], json!(true));
    assert_eq!(declared.traits["anonymous_exposable"], json!(false));
    assert_eq!(declared.default, Some(json!("advance")));
    assert!(
        declared.accepted,
        "a value of the type passes, new field included"
    );
    assert_eq!(declared.refused_at, ["value/timing"]);
    assert_eq!(declared.bare_refused_at, ["value"]);
}

/// What the service declares of a setting after a publisher other than its
/// owner wrote to the registry under the setting's name.
#[derive(Debug)]
struct Overwritten {
    /// Whether the registry took the second publisher's revision.
    admitted: Verdict,
    /// The module the service files the declaration under.
    owner: String,
    /// The step-up requirement the service reconciles.
    requires_step_up: Option<bool>,
    /// The settings the service declares.
    declared: Vec<String>,
    /// What the service reports of the registry's copies.
    divergences: Vec<(String, Divergence)>,
}

const TIMING_V2: &str = "cf.bss.pricing.default_timing.v2~";

/// The owning gear (`bss-pricing`), a gear of this process, publishes a
/// setting that requires step-up. A second publisher then publishes, under its
/// own name, a revision of the same type without it and a higher major of it.
struct ForeignRevision(mpsc::UnboundedSender<Result<Overwritten, String>>);

impl ForeignRevision {
    async fn run(ctx: &GearCtx) -> Result<Overwritten, String> {
        PreparedGtsPublication::prepare(
            SettingsService::default().descriptor(),
            ctx.config_provider(),
            &ctx.client_hub(),
        )
        .map_err(|e| format!("prepare: {e:#}"))?
        .publish(ctx.cancellation_token(), Arc::new(|_: &str| {}))
        .await
        .map_err(|e| format!("publish: {e:#}"))?;

        let guarded = json!({ "scope_class": "local", "data_classification": "public",
                              "requires_step_up": true });
        let authored = setting_type(TIMING, &timing_value(), &guarded);
        SettingOwner::submit_as(ctx, "bss-pricing", std::slice::from_ref(&authored)).await?;
        let lowered = json!({ "scope_class": "local", "data_classification": "public",
                              "requires_step_up": false });
        let admitted = SettingOwner::verdict_as(
            ctx,
            "some-other-gear",
            setting_type(TIMING, &timing_value(), &lowered),
        )
        .await?;
        SettingOwner::submit_as(
            ctx,
            "some-other-gear",
            &[setting_type(TIMING_V2, &timing_value(), &lowered)],
        )
        .await?;

        // What the service declares from: the documents the gears of this
        // process carry, here the owner's one.
        let process = Arc::new(ProcessPublishedSettings::from_documents([authored]));
        let listed = process.list().await.map_err(|e| format!("list: {e:?}"))?;
        let key = format!("{SETTING_TYPE_BASE_V2}{TIMING}");
        let timing = listed
            .iter()
            .find(|listed| listed.type_id == key)
            .ok_or_else(|| format!("`{key}` is not declared"))?;
        let parsed = settings_service_sdk::SettingKey::parse(&key).map_err(|e| format!("{e}"))?;
        let owner = cf_gears_settings_service::domain::contribution::published::owner_of(&parsed);
        let declared = cf_gears_settings_service::domain::contribution::published::declaration_of(
            parsed, timing,
        )
        .map_err(|(code, why)| format!("{code}: {why}"))?;

        let watch = PublishedTypeWatch::new(
            Arc::new(RegistryPublishedSettings::new(ctx.client_hub())),
            Arc::clone(&process),
        );
        let divergences = watch
            .divergences()
            .await
            .map_err(|e| format!("compare: {e:?}"))?;
        Ok(Overwritten {
            admitted,
            owner,
            requires_step_up: declared.requires_step_up,
            declared: listed.into_iter().map(|listed| listed.type_id).collect(),
            divergences,
        })
    }
}

#[async_trait]
impl Gear for ForeignRevision {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let report = Self::run(ctx).await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

#[tokio::test]
async fn a_publisher_other_than_the_owner_cannot_lower_the_access_rules_of_its_setting() {
    let read =
        under_the_real_registry(|reports| Arc::new(ForeignRevision(reports)) as Arc<dyn Gear>)
            .await
            .expect("the setting is published and declared");
    // The registry itself still takes the second publisher's revision: it does
    // not say who published a type. The service does not follow it.
    assert_eq!(read.admitted, Verdict::Admitted, "{read:?}");
    assert_eq!(read.owner, "cf.bss");
    assert_eq!(
        read.requires_step_up,
        Some(true),
        "a publisher other than `cf.bss` dropped the step-up requirement of its setting: {read:?}"
    );
    // The higher major the second publisher shipped is no setting here.
    let key = |derived: &str| format!("{SETTING_TYPE_BASE_V2}{derived}");
    assert_eq!(read.declared, [key(TIMING)]);
    // Both are reported.
    assert_eq!(
        read.divergences,
        [
            (key(TIMING), Divergence::Revised),
            (key(TIMING_V2), Divergence::NotOfThisProcess),
        ]
    );
}

/// What became of the types this service registers for settings contributed by
/// a call, in the registry's own managed store.
#[derive(Debug)]
struct Registered {
    /// The stored document after each step, with its resource version.
    steps: Vec<(&'static str, Value, u64)>,
    /// The refusal of a registration under another value type.
    drift: String,
    /// The refusal of a registration under a key whose type was deleted.
    deleted: String,
    /// The refusal of a registration under a value type at major 0.
    unstable: (String, &'static str),
    /// Whether a boolean and a text pass as values of the flag's own type.
    judged: (bool, bool),
}

/// A value type at major 0.
const UNSTABLE: &str = "gts.cf.settings_demo.values.limit.v0~";

/// The entry a deployment opens the settings of vendor `acme` with.
fn admitting_acme() -> Value {
    let mut policy = serde_json::Map::new();
    policy.insert(
        format!(
            "{}acme.settings.*",
            settings_service_sdk::gts::SETTING_TYPE_BASE
        ),
        json!({ "allowed_vendors": ["acme"] }),
    );
    policy.into()
}

/// Publishes the Settings manifest, then registers setting types through the
/// registrar the gear binds, from inside a transaction of a database of its
/// own, as a contribution's reconcile and an administrator's create do.
struct Registering(mpsc::UnboundedSender<Result<Registered, String>>);

impl Registering {
    async fn run(ctx: &GearCtx) -> Result<Registered, String> {
        use settings_service_sdk::catalogue::{BOOL_FLAG, STRING};
        use toolkit_db::legacy::{DBProvider, DbExt as _};

        PreparedGtsPublication::prepare(
            SettingsService::default().descriptor(),
            ctx.config_provider(),
            &ctx.client_hub(),
        )
        .map_err(|e| format!("prepare: {e:#}"))?
        .publish(ctx.cancellation_token(), Arc::new(|_: &str| {}))
        .await
        .map_err(|e| format!("publish: {e:#}"))?;

        let db: DBProvider<toolkit_db::DbError> = DBProvider::new(
            toolkit_db::connect_db("sqlite::memory:", toolkit_db::ConnectOpts::default())
                .await
                .map_err(|e| format!("the service's own database: {e}"))?,
        );
        let hub = ctx.client_hub();
        let in_a_transaction = |key: settings_service_sdk::SettingKey, value_type: &'static str| {
            let registrar = TypesRegistryRegistrar::new(Arc::clone(&hub));
            let validator = GtsTypeValidator::new(RegistryTypes::new(Arc::clone(&hub)));
            let db = db.clone();
            async move {
                db.db()
                    .transaction_ref_mapped::<_, (), DomainError>(move |_tx| {
                        Box::pin(async move {
                            validator
                                .ensure_value_type(TypeReader::Service, value_type)
                                .await?
                                .map_err(|refusal| DomainError::Internal {
                                    diagnostic: format!("{refusal:?}"),
                                })?;
                            registrar.register_setting_type(&key, value_type).await
                        })
                    })
                    .await
            }
        };
        let compose = |leaf: &str| {
            settings_service_sdk::SettingKey::compose("acme", "network", leaf)
                .map_err(|e| format!("{e}"))
        };
        let id_of = |key: &settings_service_sdk::SettingKey| {
            gts::GtsId::try_new(key.as_str()).map_err(|e| format!("{e}"))
        };

        let key = compose("enable_proxy")?;
        let id = id_of(&key)?;
        let wanted = setting_type_schema(&key, BOOL_FLAG);
        let mut steps = Vec::new();
        for step in ["created", "registered again"] {
            in_a_transaction(key.clone(), BOOL_FLAG)
                .await
                .map_err(|e| format!("{step}: {e:?}"))?;
            let versions = stored_versions(ctx, &[(id.clone(), wanted.clone())]).await?;
            steps.push((step, wanted.clone(), versions[0]));
        }

        // An earlier build's wording of the same type, under another key.
        let reworded = compose("reworded")?;
        let reworded_id = id_of(&reworded)?;
        let mut earlier = setting_type_schema(&reworded, BOOL_FLAG);
        earlier["description"] = json!("An earlier wording.");
        SettingOwner::submit_as(ctx, SETTINGS, &[(reworded_id.clone(), earlier.clone())]).await?;
        let versions = stored_versions(ctx, &[(reworded_id.clone(), earlier.clone())]).await?;
        steps.push(("an earlier wording", earlier, versions[0]));
        in_a_transaction(reworded.clone(), BOOL_FLAG)
            .await
            .map_err(|e| format!("reworded: {e:?}"))?;
        let current = setting_type_schema(&reworded, BOOL_FLAG);
        let versions = stored_versions(ctx, &[(reworded_id, current.clone())]).await?;
        steps.push(("updated", current, versions[0]));

        let refusal = |outcome: Result<(), DomainError>| match outcome {
            Err(DomainError::Conflict { detail }) => Ok(detail),
            other => Err(format!("expected a conflict, got {other:?}")),
        };
        let drift = refusal(in_a_transaction(key.clone(), STRING).await)?;
        // The held document is the one it was.
        stored_versions(ctx, &[(id.clone(), wanted.clone())]).await?;

        let validator = GtsTypeValidator::new(RegistryTypes::new(Arc::clone(&hub)));
        let mut judged = Vec::new();
        for value in [json!(true), json!("yes")] {
            judged.push(
                validator
                    .validate_value(TypeReader::Service, BOOL_FLAG, &value)
                    .await
                    .map_err(|e| format!("validate: {e:?}"))?
                    .is_accepted(),
            );
        }

        // A value type at major 0 is registered and builds; what refuses it is
        // the setting type, stable and referring to it.
        let document = json!({
            "$id": format!("gts://{UNSTABLE}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "integer"
        });
        let unstable_id = gts::GtsId::try_new(UNSTABLE).map_err(|e| format!("{e}"))?;
        SettingOwner::submit(ctx, &[(unstable_id, document)]).await?;
        let unstable = match in_a_transaction(compose("limit")?, UNSTABLE).await {
            Err(DomainError::Validation { field, code, .. }) => (field, code),
            other => return Err(format!("expected the value type refused, got {other:?}")),
        };

        Self::delete(ctx, &id).await?;
        let deleted = match in_a_transaction(key, BOOL_FLAG).await {
            Err(DomainError::SettingTypeDeleted { detail }) => detail,
            other => return Err(format!("expected the type deleted, got {other:?}")),
        };
        Ok(Registered {
            steps,
            drift,
            deleted,
            unstable,
            judged: (judged[0], judged[1]),
        })
    }

    async fn delete(ctx: &GearCtx, id: &gts::GtsId) -> Result<(), String> {
        use types_registry_sdk::{
            DeleteEntitiesRequest, DeleteItem, DeletionOutcome, IdempotencyKey,
        };

        let platform = ctx
            .client_hub()
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| format!("resolve the platform API: {e}"))?;
        let marker = PlatformSecurityContext::outbound_marker();
        let operation = platform
            .delete_entities(
                &marker,
                IdempotencyKey::generate(),
                DeleteEntitiesRequest {
                    items: vec![DeleteItem {
                        key: EntityKey::GtsId(id.clone()),
                        expected_resource_version: 1,
                    }],
                    dry_run: false,
                    publisher: PublisherContext {
                        name: SETTINGS.to_owned(),
                        version: "1.0.0".parse().map_err(|e| format!("version: {e}"))?,
                    },
                },
            )
            .await
            .map_err(|e| format!("delete: {e}"))?;
        for _ in 0..200 {
            let polled = platform
                .get_operation(&marker, operation.operation_id)
                .await
                .map_err(|e| format!("poll the deletion: {e}"))?;
            if polled.status() != types_registry_sdk::OperationStatus::Completed {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            let types_registry_sdk::Operation::Deletion(deletion) = polled else {
                return Err(format!("the deletion of {id} was polled as something else"));
            };
            return match deletion.items.as_slice() {
                [item]
                    if item.entity_key == EntityKey::GtsId(id.clone())
                        && matches!(item.outcome, DeletionOutcome::Succeeded { .. }) =>
                {
                    Ok(())
                }
                other => Err(format!("{id} was not deleted: {other:?}")),
            };
        }
        Err("the deletion did not complete".to_owned())
    }
}

#[async_trait]
impl Gear for Registering {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let report = Self::run(ctx).await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

#[tokio::test]
async fn a_setting_type_is_registered_in_the_managed_store_from_inside_a_transaction() {
    let registered = under_a_registry_admitting(admitting_acme(), |reports| {
        Arc::new(Registering(reports)) as Arc<dyn Gear>
    })
    .await
    .expect("the registrations are decided");

    let versions: Vec<(&str, u64)> = registered
        .steps
        .iter()
        .map(|(step, _, version)| (*step, *version))
        .collect();
    assert_eq!(
        versions,
        [
            ("created", 1),
            ("registered again", 1),
            ("an earlier wording", 1),
            ("updated", 2),
        ],
        "a repeat writes nothing; another document of the same value type is one revision"
    );
    for value_type in [
        settings_service_sdk::catalogue::BOOL_FLAG,
        settings_service_sdk::catalogue::STRING,
    ] {
        assert!(
            registered.drift.contains(value_type),
            "{}",
            registered.drift
        );
    }
    assert!(
        registered.deleted.contains("deleted"),
        "{}",
        registered.deleted
    );
    assert_eq!(
        registered.unstable,
        (
            "value_type_id".to_owned(),
            cf_gears_settings_service::field::VALUE_TYPE_UNSUPPORTED
        )
    );
    assert_eq!(registered.judged, (true, false));
}

/// Registers a setting type of vendor `acme` and one of vendor `cf` under a
/// registry whose policy names neither.
struct ClosedRegion(mpsc::UnboundedSender<Result<VendorOutcomes, String>>);

/// What registering a type of vendor `acme`, then of vendor `cf`, came to.
type VendorOutcomes = [Result<(), DomainError>; 2];

#[async_trait]
impl Gear for ClosedRegion {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        use settings_service_sdk::catalogue::BOOL_FLAG;

        let report = async {
            BrokerListing::list(ctx).await?;
            let registrar = TypesRegistryRegistrar::new(ctx.client_hub());
            let mut outcomes = Vec::new();
            for vendor in ["acme", "cf"] {
                let key = settings_service_sdk::SettingKey::compose(vendor, "network", "proxy")
                    .map_err(|e| format!("{e}"))?;
                outcomes.push(registrar.register_setting_type(&key, BOOL_FLAG).await);
            }
            VendorOutcomes::try_from(outcomes).map_err(|_| "two outcomes".to_owned())
        }
        .await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

#[tokio::test]
async fn a_vendor_the_registration_policy_does_not_name_is_refused_for_the_vendor() {
    let [acme, platform] =
        under_the_real_registry(|reports| Arc::new(ClosedRegion(reports)) as Arc<dyn Gear>)
            .await
            .expect("decided");
    match acme {
        Err(DomainError::Validation { field, code, .. }) => {
            assert_eq!(field, "vendor");
            assert_eq!(code, cf_gears_settings_service::field::VENDOR_NOT_ADMITTED);
        }
        other => panic!("expected the refusal of the vendor, got {other:?}"),
    }
    platform.expect("the platform's own vendor needs no entry");
}

/// Submits this gear's `cache_invalidate` event type with a `data` its base
/// does not admit, and reports the registry's decision.
struct WidenedEvent(mpsc::UnboundedSender<Result<Verdict, String>>);

#[async_trait]
impl Gear for WidenedEvent {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        use cf_gears_settings_service::infra::event_schemas::cache_invalidate_event_type_schema;
        use settings_service_sdk::gts::CACHE_INVALIDATE_EVENT_TYPE;

        let mut widened = cache_invalidate_event_type_schema();
        widened["allOf"][1]["properties"]["data"] = json!({ "type": "string" });
        // The manifest first: the event base and the topic the type names.
        let report = async {
            BrokerListing::list(ctx).await?;
            let id =
                gts::GtsId::try_new(CACHE_INVALIDATE_EVENT_TYPE).map_err(|e| format!("{e}"))?;
            SettingOwner::verdict_as(ctx, SETTINGS, (id, widened)).await
        }
        .await;
        let failure = report.as_ref().err().cloned();
        drop(self.0.send(report));
        failure.map_or(Ok(()), |reason| anyhow::bail!("{PUBLISHER}: {reason}"))
    }
}

#[tokio::test]
async fn an_event_type_whose_data_widens_the_base_is_refused() {
    // Control of the admission of the manifest above: the registry does check
    // `data` against the event base, so an incompatible generated schema would
    // not have been admitted.
    let verdict =
        under_the_real_registry(|reports| Arc::new(WidenedEvent(reports)) as Arc<dyn Gear>)
            .await
            .expect("decided");
    assert_eq!(
        verdict,
        Verdict::Refused(AdmissionFailureReason::InvalidSchema)
    );
}

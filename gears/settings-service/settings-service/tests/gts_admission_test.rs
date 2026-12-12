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
//! value-type catalogue and the permission catalogue. A double of the registry
//! accepts any document; this is the registry's validator saying yes to each.
//!
//! A second fixture registers a setting type the way `register_settings`
//! does for the gear that hands it in: through this service's own
//! registration, which is the only place the type reaches the registry from.
//! The service does not read the type back — it declares the setting from the
//! document the gear hands it — so what is pinned here is that the two agree:
//! the registry admits the document, and resolves it to the traits the
//! service reads off the same document itself. It also pins what the design
//! rests on in the registry's own rules: a value that is no object is
//! refused, both a setting's value and the base's vocabulary grow by a
//! revision under the same identifier, and a document the registry refuses
//! costs the others of the same call nothing. A third fixture shows why the
//! registry's copy is not what a setting is declared from: the registry takes
//! a revision of a setting type from a publisher other than its owner.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cf_gears_settings_service::SettingsService;
use cf_gears_settings_service::domain::validation::TypeValidator as _;
use cf_gears_settings_service::infra::setting_type_registration::SettingTypeRegistration;
use cf_gears_settings_service::infra::setting_types::{ResolvedSettingType, SettingTypes, resolve};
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
    EntityKey, EntityLookup, FieldSelection, GtsTypeId, Origin, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt as _, Projection, PublisherContext, ReadOptions, ReconcileOptions,
    ReconcileOutcome, ReconcileReport, TypesRegistryClient,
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
    let dir = std::env::temp_dir().join(format!("settings-gts-admission-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let dsn = format!("sqlite://{}?mode=rwc", dir.join("registry.db").display());
    let registry_entry =
        json!({ "config": {}, "database": { "dsn": dsn, "pool": { "max_conns": 4 } } });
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
    // The two setting bases, the resource-type stubs, the value-type
    // catalogue and one permission per enforced pair.
    assert_eq!(
        published,
        2 + 3 + settings_service_sdk::catalogue::CATALOGUE.len() + 12
    );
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

/// The traits the registry resolved the type `key` to.
async fn registry_traits(ctx: &GearCtx, key: &str) -> Result<Value, String> {
    let platform = ctx
        .client_hub()
        .get::<dyn PlatformTypesRegistryApi>()
        .map_err(|e| format!("resolve the platform API: {e}"))?;
    let type_id = GtsTypeId::try_new(key).map_err(|e| format!("{e}"))?;
    platform
        .get_type_schema(
            &PlatformSecurityContext::outbound_marker(),
            &type_id,
            ReadOptions::new()
                .with_projection(FieldSelection::with(&[EntityField::EffectiveTraits])),
        )
        .await
        .map_err(|e| format!("read `{key}` back: {e:?}"))?
        .effective_traits
        .ok_or_else(|| format!("the registry answered `{key}` without its traits"))
}

/// The service's own reading of one setting type document.
fn own_reading(document: &Value) -> Result<ResolvedSettingType, String> {
    let [read] = <[_; 1]>::try_from(resolve(std::slice::from_ref(document)))
        .map_err(|reads| format!("{} readings of one document", reads.len()))?;
    read.map_err(|unread| format!("{}: {:?}", unread.named, unread.refusal))
}

/// The registry's answer for each of `documents`, registered the way
/// `register_settings` registers the types a gear hands in: through this
/// service's own registration.
async fn registered_by_the_service(
    ctx: &GearCtx,
    documents: &[(gts::GtsId, Value)],
) -> Result<Vec<Verdict>, String> {
    let handed_in: Vec<(settings_service_sdk::SettingKey, Value)> = documents
        .iter()
        .map(|(id, document)| {
            settings_service_sdk::SettingKey::parse(id.as_ref())
                .map(|key| (key, document.clone()))
                .map_err(|e| format!("{id}: {e}"))
        })
        .collect::<Result<_, _>>()?;
    let answers = SettingTypeRegistration::new(ctx.client_hub(), ctx.cancellation_token().clone())
        .register(&handed_in)
        .await
        .map_err(|e| format!("the registration did not answer: {e:?}"))?;
    answers
        .into_iter()
        .zip(documents)
        .map(|(answer, (id, _))| match answer {
            Ok(()) => Ok(Verdict::Admitted),
            // The registry's reason is carried in the text the gear is told.
            Err(why) => [
                AdmissionFailureReason::InvalidSchema,
                AdmissionFailureReason::IncompatibleWithBaseline,
            ]
            .into_iter()
            .find(|reason| why.ends_with(&format!("({reason})")))
            .map(Verdict::Refused)
            .ok_or_else(|| format!("{id}: refused for a reason not expected here: {why}")),
        })
        .collect()
}

/// What the registry and the service make of a setting type its gear hands
/// in.
#[derive(Debug)]
struct Declared {
    /// The traits the registry resolved the published type to.
    registry_traits: Value,
    /// The traits the service reads off the same document.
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
    /// The names of the broken types this service's own reading takes.
    broken_read_here: Vec<String>,
    /// The registry's answers for one call of three types, the second broken.
    one_call: Vec<Verdict>,
    /// How the registry answered each change under an identifier it holds: its
    /// name and the registry's decision.
    revisions: Vec<(String, Verdict)>,
}

/// Publishes the Settings manifest and then has the service register, as it
/// does for an owning gear's call, setting types derived from the second
/// base.
struct SettingOwner(mpsc::UnboundedSender<Result<Declared, String>>);

impl SettingOwner {
    /// The owning gear hands `documents` in: the service registers them.
    async fn submit(ctx: &GearCtx, documents: &[(gts::GtsId, Value)]) -> Result<(), String> {
        let verdicts = registered_by_the_service(ctx, documents).await?;
        if verdicts.iter().all(|verdict| *verdict == Verdict::Admitted) {
            Ok(())
        } else {
            Err(format!("not every document is admitted: {verdicts:?}"))
        }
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

    /// The registry's decision on a document its owning gear hands in.
    async fn verdict(ctx: &GearCtx, document: (gts::GtsId, Value)) -> Result<Verdict, String> {
        let [verdict] = <[_; 1]>::try_from(registered_by_the_service(ctx, &[document]).await?)
            .map_err(|verdicts| format!("{} answers for one document", verdicts.len()))?;
        Ok(verdict)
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

        let key = format!("{SETTING_TYPE_BASE_V2}{TIMING}");
        let authored = setting_type(TIMING, &timing_value(), &local());
        Self::submit(ctx, std::slice::from_ref(&authored)).await?;
        // The same document, as the registry resolved it and as the service
        // reads it: against the same base, before anything revises either.
        let registry_traits = registry_traits(ctx, &key).await?;
        let own = own_reading(&authored.1)?;
        // Each breaks the base in one way. A gear's document reaches the
        // registry only past this service's own reading, which turns each
        // away first; the registry, asked all the same, refuses it too.
        let mut broken = Vec::new();
        let mut broken_read_here = Vec::new();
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
            let document = setting_type(derived, &value, &traits);
            if own_reading(&document.1).is_ok() {
                broken_read_here.push(name.to_owned());
            }
            let admitted = Self::verdict(ctx, document).await?;
            broken.push((name.to_owned(), admitted));
        }

        // One call of three types, the second of which the registry refuses:
        // the refusal costs the other two nothing.
        let one_call = registered_by_the_service(
            ctx,
            &[
                setting_type(
                    "cf.bss.pricing.first_of_three.v1~",
                    &timing_value(),
                    &local(),
                ),
                setting_type(
                    "cf.bss.pricing.second_of_three.v1~",
                    &timing_value(),
                    &json!({ "scope_class": "regional", "data_classification": "public" }),
                ),
                setting_type(
                    "cf.bss.pricing.third_of_three.v1~",
                    &timing_value(),
                    &local(),
                ),
            ],
        )
        .await?;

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
        // A build rolled back past that revision hands in the type it ships,
        // without the optional field; the later build then runs again.
        let admitted = Self::verdict(ctx, setting_type(TIMING, &timing_value(), &local())).await?;
        revisions.push((
            "an earlier build hands in the type it ships".to_owned(),
            admitted,
        ));
        let admitted = Self::verdict(ctx, setting_type(TIMING, &wider, &local())).await?;
        revisions.push((
            "the later build hands its own in again".to_owned(),
            admitted,
        ));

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

        // The value check as the service runs it: against the type its gear
        // handed in — here the revision with the optional field — and the
        // call-declared types left to the client the registry binds for them.
        let types = Arc::new(SettingTypes::new());
        let revised = own_reading(&setting_type(TIMING, &wider, &local()).1)?;
        types.hold(&revised.key, revised.published);
        let legacy = ctx
            .client_hub()
            .get::<dyn TypesRegistryClient>()
            .map_err(|e| format!("resolve the registry client: {e}"))?;
        let validator = GtsTypeValidator::new(legacy).with_published_types(types as _);
        let fields_of =
            |result: cf_gears_settings_service::domain::validation::ValidationResult| {
                result
                    .violations
                    .into_iter()
                    .map(|violation| violation.field)
                    .collect::<Vec<_>>()
            };
        let accepted = validator
            .validate_value(&key, &json!({ "timing": "arrears", "note": "x" }))
            .await
            .map_err(|e| format!("validate: {e:?}"))?
            .is_accepted();
        let refused_at = fields_of(
            validator
                .validate_value(&key, &json!({ "timing": "weekly" }))
                .await
                .map_err(|e| format!("validate: {e:?}"))?,
        );
        let bare_refused_at = fields_of(
            validator
                .validate_value(&key, &json!("arrears"))
                .await
                .map_err(|e| format!("validate: {e:?}"))?,
        );

        Ok(Declared {
            registry_traits,
            traits: own.setting.effective_traits.clone(),
            default: own
                .setting
                .content
                .pointer("/properties/value/properties/timing/default")
                .cloned(),
            accepted,
            refused_at,
            bare_refused_at,
            broken,
            broken_read_here,
            one_call,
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
        declared.registry_traits, declared.traits,
        "the registry and the service resolve one document to the same traits"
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
    assert_eq!(
        declared.broken_read_here, [""; 0],
        "this service reads each of them as a setting type, and would send it to the registry"
    );
    assert_eq!(
        declared.one_call,
        [
            Verdict::Admitted,
            Verdict::Refused(AdmissionFailureReason::InvalidSchema),
            Verdict::Admitted
        ],
        "a refused document costs the others of its call nothing"
    );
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
            // A revision is one-way: the earlier document is no revision of
            // the later one, so the earlier build is told so for this setting.
            (
                "an earlier build hands in the type it ships",
                Verdict::Refused(AdmissionFailureReason::IncompatibleWithBaseline)
            ),
            ("the later build hands its own in again", Verdict::Admitted),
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

/// What the registry holds and what the service declares of a setting after a
/// publisher other than its owner wrote to the registry under the setting's
/// name.
#[derive(Debug)]
struct Overwritten {
    /// Whether the registry took the second publisher's revision.
    admitted: Verdict,
    /// The step-up requirement the registry's copy states by now.
    registry_requires_step_up: Value,
    /// The step-up requirement the service reconciles.
    requires_step_up: Option<bool>,
    /// The registry's answer when the owner hands its own type in again, at
    /// its next start, and the step-up requirement the registry's copy states
    /// after it.
    owner_again: Verdict,
    registry_requires_step_up_after: Value,
}

/// The owning gear hands in the type of a setting that requires step-up, and
/// the service registers it. A second publisher then writes to the registry,
/// under its own name, a revision of the same type without it.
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
        SettingOwner::submit(ctx, std::slice::from_ref(&authored)).await?;
        let lowered = json!({ "scope_class": "local", "data_classification": "public",
                              "requires_step_up": false });
        let admitted = SettingOwner::verdict_as(
            ctx,
            "some-other-gear",
            setting_type(TIMING, &timing_value(), &lowered),
        )
        .await?;
        let key = format!("{SETTING_TYPE_BASE_V2}{TIMING}");
        let registry_requires_step_up =
            registry_traits(ctx, &key).await?["requires_step_up"].clone();

        // What the service declares from: the document its owner handed in.
        let own = own_reading(&authored.1)?;
        let declared = cf_gears_settings_service::domain::contribution::published::declaration_of(
            own.key,
            &own.setting,
        )
        .map_err(|(code, why)| format!("{code}: {why}"))?;
        // The owner's next start: it hands the same document in again.
        let owner_again = SettingOwner::verdict(ctx, authored).await?;
        let registry_requires_step_up_after =
            registry_traits(ctx, &key).await?["requires_step_up"].clone();
        Ok(Overwritten {
            admitted,
            registry_requires_step_up,
            requires_step_up: declared.requires_step_up,
            owner_again,
            registry_requires_step_up_after,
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
    // The registry takes the second publisher's revision: it does not say who
    // published a type, and its copy now states what that publisher wrote.
    assert_eq!(read.admitted, Verdict::Admitted, "{read:?}");
    assert_eq!(read.registry_requires_step_up, json!(false), "{read:?}");
    // The service declares from the document the owner handed in, which no
    // other publisher can reach.
    assert_eq!(
        read.requires_step_up,
        Some(true),
        "a publisher other than the owner dropped the step-up requirement of its setting: {read:?}"
    );
    // The owner's next start puts its own document back: the registry's copy
    // is what the owner last handed in.
    assert_eq!(read.owner_again, Verdict::Admitted, "{read:?}");
    assert_eq!(
        read.registry_requires_step_up_after,
        json!(true),
        "{read:?}"
    );
}

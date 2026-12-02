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
use cf_gears_settings_service::domain::validation::TypeValidator as _;
use cf_gears_settings_service::infra::published_settings::RegistryPublishedSettings;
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
    BatchGetEntitiesRequest, BatchGetItem, EntityField, EntityKey, EntityLookup, FieldSelection,
    Origin, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt as _, Projection,
    PublisherContext, ReconcileOptions, TypesRegistryClient,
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
    /// whether it was admitted.
    broken: Vec<(String, bool)>,
    /// How the registry answered each change under an identifier it holds: its
    /// name, whether it was admitted, and whether it should have been.
    revisions: Vec<(String, bool, bool)>,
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
            let admitted = Self::submit(ctx, &[setting_type(derived, &value, &traits)])
                .await
                .is_ok();
            broken.push((name.to_owned(), admitted));
        }

        // What a published type and the published base may become under the
        // identifier they have.
        let mut revisions = Vec::new();
        let mut wider = timing_value();
        wider["properties"]["note"] = json!({ "type": "string" });
        let admitted = Self::submit(ctx, &[setting_type(TIMING, &wider, &local())])
            .await
            .is_ok();
        revisions.push((
            "a setting gains an optional field".to_owned(),
            admitted,
            true,
        ));
        let mut narrower = wider.clone();
        narrower["required"] = json!(["timing", "note"]);
        let admitted = Self::submit(ctx, &[setting_type(TIMING, &narrower, &local())])
            .await
            .is_ok();
        revisions.push((
            "a setting gains a required field".to_owned(),
            admitted,
            false,
        ));

        let base = gts::GtsId::try_new(SETTING_TYPE_BASE_V2).map_err(|e| format!("{e}"))?;
        let mut grown = settings_service_sdk::gts::setting_type_base_v2_schema();
        grown["x-gts-traits-schema"]["properties"]["review_period_days"] =
            json!({ "type": "integer", "default": 0 });
        let admitted = Self::submit_as(ctx, SETTINGS, &[(base.clone(), grown.clone())])
            .await
            .is_ok();
        revisions.push((
            "the base gains an optional trait".to_owned(),
            admitted,
            true,
        ));
        let admitted = Self::submit(
            ctx,
            &[setting_type(
                "cf.bss.pricing.reviewed.v1~",
                &timing_value(),
                &json!({ "scope_class": "local", "data_classification": "public", "review_period_days": 30 }),
            )],
        )
        .await
        .is_ok();
        revisions.push(("a setting states the new trait".to_owned(), admitted, true));
        let mut demanding = grown;
        demanding["x-gts-traits-schema"]["required"] =
            json!(["scope_class", "data_classification", "review_period_days"]);
        let admitted = Self::submit_as(ctx, SETTINGS, &[(base, demanding)])
            .await
            .is_ok();
        revisions.push((
            "the base gains a required trait".to_owned(),
            admitted,
            false,
        ));

        let platform = ctx
            .client_hub()
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| format!("resolve the platform API: {e}"))?;
        let adapter = Arc::new(RegistryPublishedSettings::new(platform));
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
        // call-declared types left to the client the registry binds for them.
        let legacy = ctx
            .client_hub()
            .get::<dyn TypesRegistryClient>()
            .map_err(|e| format!("resolve the registry client: {e}"))?;
        let validator =
            GtsTypeValidator::new(legacy).with_published_types(Arc::clone(&adapter) as _);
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
    for (name, admitted) in &declared.broken {
        assert!(!admitted, "the registry admitted a type with {name}");
    }
    for (name, admitted, expected) in &declared.revisions {
        assert_eq!(admitted, expected, "{name}");
    }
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

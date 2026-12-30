//! GTS resource types this gear attributes its errors to, and the GTS schemas
//! the gear publishes.
//!
//! The resource types below also leave this crate as authorization-label stubs
//! (submitted next to the setting-type base, published with the gear's
//! manifest), so a role-definition that names one of them resolves. A stub
//! registers the identifier and constrains nothing: it does not describe the
//! category, the declaration or the stored value. They are
//! the values that reach `NotFound.ctx.resource_type` and its
//! siblings. They are the discriminator the [`crate::SettingsError`] projection
//! uses to tell two otherwise identical `NotFound` outcomes apart: a setting
//! that was never declared, and a secret-backed setting whose stored credential
//! is gone from the store. A consumer that conflates the two takes a lost
//! credential for a setting that does not exist.

use toolkit_gts::local::gts_type_schema_raw;

/// The abstract base every setting key derives from, as a wire string.
///
/// A setting key is this followed by the setting's own derived type (ADR-002).
/// The schema registered under it is [`setting_type_base_schema`] below.
pub const SETTING_TYPE_BASE: &str = toolkit_gts::gts_id!("cf.core.settings.setting_type.v1~");

// @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-9
/// The schema of the abstract base every concrete setting type derives from.
///
/// Published with the gear's manifest: the submission below, to this crate's
/// collector (`gts_declarations()`), happens at link time, and the runtime
/// publishes the collector through the gear's `gts_publication(...)` and waits
/// for its admission before any application `init` — so the base exists before
/// any declaration path composes a derived type from it. No call is made from
/// this gear's init, and there is nothing to retry. The process-wide inventory
/// an embedded types registry drains at its own init gets the same entry.
///
/// A concrete setting is a type `SETTING_TYPE_BASE<vendor>.<package>.<category>.<name>.vN~`
/// derived from this base, narrowing `payload` to the value type its
/// declaration names — which is what lets an authorization policy name one
/// setting, or a wildcarded subtree of settings, as a resource. `payload` is
/// deliberately unconstrained here so that a derived type may narrow it to
/// **any** shape, scalar or object. The Schema Default is **not** here and not
/// in any derived type: it lives in the declaration's `default_value` alone, so
/// registration never gives it a second home.
#[must_use]
pub fn setting_type_base_schema() -> serde_json::Value {
    serde_json::json!({
        "$id": format!("gts://{SETTING_TYPE_BASE}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": "Abstract base of every setting type. A concrete setting is a type derived from this base whose payload is narrowed to the value type its declaration names; the Schema Default lives on the declaration, never in the type.",
        "type": "object",
        "properties": { "payload": {} },
        "required": ["payload"],
        "x-gts-abstract": true
    })
}

gts_type_schema_raw!(SETTING_TYPE_BASE, || setting_type_base_schema().to_string());
// @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-9

/// The abstract base of a setting declared by its own published type, as a
/// wire string.
///
/// A gear that owns a setting publishes one type derived from this base with
/// its GTS manifest, and the service reads the declaration off that type: the
/// value's shape from the narrowed `value`, the Schema Default from the
/// `default` of each field of `value`, the label and the description from
/// `title` and `description`, and everything else from the type's
/// `x-gts-traits`. A key under [`SETTING_TYPE_BASE`] is declared by a call
/// instead, and the service composes its type.
///
/// A second major rather than a revision of the first: a base published
/// without a trait vocabulary cannot gain one, because the registry compares a
/// revision with the one before it and a vocabulary narrows what the first
/// base allowed.
pub const SETTING_TYPE_BASE_V2: &str = toolkit_gts::gts_id!("cf.core.settings.setting_type.v2~");

/// Every base whose derived types declare a setting by being published.
///
/// A key under one of these is declared by its type; a key under
/// [`SETTING_TYPE_BASE`] is declared by a call. A further major of the base,
/// which only a change that narrows the trait vocabulary or the record needs,
/// is published beside these and named here: the key parser, the discovery of
/// published settings and the value check all read this list.
pub const PUBLISHED_SETTING_BASES: [&str; 1] = [SETTING_TYPE_BASE_V2];

/// The property of a published-setting base a setting holds its value under.
pub const VALUE_PROPERTY: &str = "value";

/// The most characters of a trait that is free text (`domain_affinity`,
/// `licence_feature`). Both are stored with the declaration, the first under
/// an index, and a store refuses an indexed text past a few kilobytes as a
/// failure of the write; a type that states a longer one is refused at
/// admission instead and declares nothing.
pub const SETTING_TRAIT_TEXT_MAX_CHARS: usize = 256;

/// The trait vocabulary of a setting declared by its published type: the
/// `x-gts-traits-schema` of [`SETTING_TYPE_BASE_V2`].
///
/// A derived type's `x-gts-traits` are checked against it twice, and the
/// defaults filled in each time. The registry does it at admission, against
/// the base it holds. The Settings Service does it again when it reads the
/// manifests of the gears linked into its process, against the base of its
/// own build, and declares the setting from that second reading: where the
/// two bases differ, the defaults of the running Settings build apply.
/// `scope_class` and `data_classification` have no default and
/// are required: where a setting's values may exist and how they are kept and
/// shown is never guessed. A secret setting says so in `data_classification`;
/// there is no separate `secret` trait.
///
/// The vocabulary holds the declaration's own properties and nothing about
/// the text of a value. The traits a catalogue value type carries for that
/// (`multiline`, `regex`, `cron_dialect`, `dynamic_enum_source`,
/// `entity_reference`) describe a value that is one text, and a value here is
/// an object of fields; a field states its own rules in its schema.
///
/// The vocabulary is closed, and that is what lets it grow: the registry
/// admits a revision of the base that adds an optional trait or widens an
/// enumeration, because every set of traits the earlier revision allowed is
/// still allowed. A trait outside the vocabulary is refused at admission, so
/// a misspelt name never passes for a default. Only a change that narrows the
/// vocabulary (a new required trait, a removed one, a narrowed enumeration)
/// needs a further major of the base.
#[must_use]
pub fn setting_traits_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "scope_class": {
                "type": "string",
                "enum": ["global", "cascading", "local"],
                "description": "Where values may exist and how they are inherited."
            },
            "mode": {
                "type": "string",
                "enum": ["standard", "advanced"],
                "default": "standard",
                "description": "Shown to every administrator, or in advanced mode only."
            },
            "data_classification": {
                "type": "string",
                "enum": ["public", "pii", "secret"],
                "description": "How the value is kept and shown. `public`: no special handling. `pii`: unmasked only for a caller authorized for personal data. `secret`: a credential, stored by reference, masked on every administrative path, plaintext machine-only."
            },
            "requires_step_up": {
                "type": "boolean",
                "default": true,
                "description": "Whether changing the value needs a fresh re-authentication."
            },
            "anonymous_exposable": {
                "type": "boolean",
                "default": false,
                "description": "Whether the effective value may be served on the unauthenticated read surface."
            },
            "domain_affinity": {
                "type": "string",
                "maxLength": SETTING_TRAIT_TEXT_MAX_CHARS,
                "description": "Administrative domain the setting belongs to."
            },
            "licence_feature": {
                "type": "string",
                "maxLength": SETTING_TRAIT_TEXT_MAX_CHARS,
                "description": "The licence feature that gates the setting."
            }
        },
        "required": ["scope_class", "data_classification"]
    })
}

/// The schema of [`SETTING_TYPE_BASE_V2`]: the record of one value of a
/// setting, and the trait vocabulary a derived type states its declaration in.
///
/// The record is closed. It names the setting (`type`, the derived type's own
/// id), the tenant the value belongs to, optionally the subject it is for, and
/// the `value` itself. `value` is always an object: a derived type narrows it
/// to the fields of its setting, and a setting of one flag or one text is an
/// object of one field. An object can gain an optional field in a later
/// revision of the same type; a bare scalar could not change at all.
#[must_use]
pub fn setting_type_base_v2_schema() -> serde_json::Value {
    serde_json::json!({
        "$id": format!("gts://{SETTING_TYPE_BASE_V2}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Setting (base)",
        "description": "Abstract base of a setting declared by its own published type. A concrete setting is a type derived from this base: `value` narrowed to the fields of the setting, each field carrying its Schema Default as `default`; `title` and `description` as its label and description; and the rest of the declaration in `x-gts-traits`.",
        "type": "object",
        "required": ["type", "tenant_id", VALUE_PROPERTY],
        "properties": {
            "type": {
                "description": "GTS type identifier of the setting.",
                "type": "string",
                "x-gts-type-ref": "/$id"
            },
            "tenant_id": {
                "description": "The tenant the value belongs to.",
                "type": "string",
                "format": "uuid"
            },
            "subject_type": {
                "description": "GTS type of the object the value is for. Absent when the value is the tenant's own.",
                "type": "string",
                "x-gts-type-ref": format!("{}*", toolkit_gts::GTS_ID_PREFIX)
            },
            "subject_id": {
                "description": "The object the value is for.",
                "type": "string",
                "format": "uuid"
            },
            VALUE_PROPERTY: {
                "description": "The value of the setting. A derived type states its fields.",
                "type": "object"
            }
        },
        "dependencies": {
            "subject_type": ["subject_id"],
            "subject_id": ["subject_type"]
        },
        "additionalProperties": false,
        "x-gts-abstract": true,
        "x-gts-traits-schema": setting_traits_schema()
    })
}

gts_type_schema_raw!(SETTING_TYPE_BASE_V2, || setting_type_base_v2_schema()
    .to_string());

/// The activation signal subject: the `subject_type` of `cache_invalidate` and
/// of the filtered `change_notification`. A signal describes a tenant's
/// settings, not one key, so the subject is a control-plane type of this gear.
/// The gear publishes its schema with its manifest.
pub const ACTIVATION_SUBJECT_TYPE: &str = toolkit_gts::gts_id!("cf.core.settings.activation.v1~");

// @cpt-begin:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-1
/// The schema published under [`ACTIVATION_SUBJECT_TYPE`]: a control-plane
/// type naming the entity a signal is about. The body is `id`-only; the
/// registry needs the type identifier known, because a signal's `subject_type`
/// names it. The same document in every build of the gear, so its publication
/// is always a repeat.
#[must_use]
pub fn activation_subject_type_schema() -> serde_json::Value {
    serde_json::json!({
        "$id": format!("gts://{ACTIVATION_SUBJECT_TYPE}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": "Subject type of the Settings Service activation signals: a signal describes a tenant's settings, not one key.",
        "type": "object",
        "properties": { "id": { "type": "string" } },
        "required": ["id"]
    })
}

// Published with the gear's manifest, as the `setting_type` base is: the
// runtime admits the manifest before any application `init`, so the subject
// type exists before the broker resolves and the event type that names it
// registers. Gear init calls nothing and never waits.
gts_type_schema_raw!(ACTIVATION_SUBJECT_TYPE, || activation_subject_type_schema()
    .to_string());
// @cpt-end:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-1

/// The topic the replicas' `cache_invalidate` broadcasts travel on: an instance
/// of the broker's topic base. Only this service's own replicas read it.
pub const CACHE_TOPIC_ID: &str =
    toolkit_gts::gts_id!("cf.core.events.topic.v1~cf.core.settings.cache.v1");

/// The event type of the `cache_invalidate` broadcast: a derived schema of the
/// broker's event base. The body and its schemas live in the gear.
pub const CACHE_INVALIDATE_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.cache_invalidate.v1~");

/// The topic the filtered `change_notification` of consumer activation travels
/// on: an instance of the broker's topic base. A consuming gear joins it with
/// one interest per subscription tenant.
pub const ACTIVATION_TOPIC_ID: &str =
    toolkit_gts::gts_id!("cf.core.events.topic.v1~cf.core.settings.activation.v1");

/// The event type of the filtered `change_notification`: a derived schema of
/// the broker's event base. It names the tenant, the subscriber and the keys
/// with their `change_ref`, never a value.
pub const CHANGE_NOTIFICATION_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.change_notification.v1~");

/// The topic the gear's domain events travel on — what happened to values,
/// declarations and secrets: an instance of the broker's topic base. Any gear
/// granted `consume` on it may read them; the bodies are in
/// [`crate::events`].
pub const EVENTS_TOPIC_ID: &str =
    toolkit_gts::gts_id!("cf.core.events.topic.v1~cf.core.settings.events.v1");

/// A value was stored. Body: [`crate::events::ValueChanged`].
pub const VALUE_CHANGED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.value_changed.v1~");

/// A value change was rejected. Body: [`crate::events::ValueChangeFailed`].
pub const VALUE_CHANGE_FAILED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.value_change_failed.v1~");

/// A gear's declaration was stored by its reconcile. Body:
/// [`crate::events::DeclarationChanged`].
pub const DECLARATION_REGISTERED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.declaration_registered.v1~");

/// A contributed declaration's descriptive metadata changed in place. Body:
/// [`crate::events::DeclarationChanged`].
pub const DECLARATION_UPDATED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.declaration_updated.v1~");

/// A declaration left resolution. Body: [`crate::events::DeclarationChanged`].
pub const DECLARATION_RETIRED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.declaration_retired.v1~");

/// A retired declaration is live again. Body:
/// [`crate::events::DeclarationChanged`].
pub const DECLARATION_REACTIVATED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.declaration_reactivated.v1~");

/// A secret's plaintext was resolved through the machine-only reader path.
/// Body: [`crate::events::SecretUsed`].
pub const SECRET_USED_EVENT_TYPE: &str =
    toolkit_gts::gts_id!("cf.core.events.event.v1~cf.core.settings.secret_used.v1~");

/// A setting declaration — the record of what a setting *is*.
pub const DECLARATION_SCHEMA: &str = toolkit_gts::gts_id!("cf.core.settings.declaration.v1~");

/// A stored setting value at some scope — what a setting currently *holds*.
pub const VALUE_SCHEMA: &str = toolkit_gts::gts_id!("cf.core.settings.value.v1~");

/// A settings category.
pub const CATEGORY_SCHEMA: &str = toolkit_gts::gts_id!("cf.core.settings.category.v1~");

// # Why the resource types are published as stubs
//
// The permission catalogue names these types as `resource_type`, and the
// platform role-definition validator resolves a rule's target type through the
// types registry, so each must be registered. What is registered is an
// authorization label, not the shape of the resource: the registry lets a
// published type only be widened in place and gives publishers no ordering, so
// a body that tracked the gear's representations would differ between two
// builds of the gear, and the older build (a rollback, a restart in the middle
// of a rollout) would be refused at publication and would not start. A stub is
// the same document in every build, so its publication is always a repeat.

/// The body published under a resource type: an authorization label.
///
/// Draft-07, `type: object` and nothing else — no `properties`, no `required`,
/// no `additionalProperties`. The key set and every value are fixed by
/// `type_id` and `title`, so every build of the gear publishes the same
/// document.
fn authz_label_schema(type_id: &str, title: &str) -> serde_json::Value {
    serde_json::json!({
        "$id": format!("gts://{type_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": title,
        "description": "Authorization label: this identifier is what a role definition names as the target type of a rule. The body deliberately constrains nothing and does not describe the resource's representation.",
        "type": "object"
    })
}

/// The stub registered under [`CATEGORY_SCHEMA`]: an authorization label, not
/// a description of a category (see [`authz_label_schema`]).
fn category_schema() -> serde_json::Value {
    authz_label_schema(CATEGORY_SCHEMA, "Settings category")
}

/// The stub registered under [`DECLARATION_SCHEMA`]: an authorization label,
/// not a description of a declaration (see [`authz_label_schema`]).
fn declaration_schema() -> serde_json::Value {
    authz_label_schema(DECLARATION_SCHEMA, "Setting declaration")
}

/// The stub registered under [`VALUE_SCHEMA`]: an authorization label, not a
/// description of a stored value (see [`authz_label_schema`]).
fn value_schema() -> serde_json::Value {
    authz_label_schema(VALUE_SCHEMA, "Setting value")
}

gts_type_schema_raw!(DECLARATION_SCHEMA, || declaration_schema().to_string());

gts_type_schema_raw!(VALUE_SCHEMA, || value_schema().to_string());

gts_type_schema_raw!(CATEGORY_SCHEMA, || category_schema().to_string());

/// Typed view of the wire `resource_type` strings above.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    /// [`DECLARATION_SCHEMA`]
    Declaration,
    /// [`VALUE_SCHEMA`]
    Value,
    /// [`CATEGORY_SCHEMA`]
    Category,
    /// A resource type this SDK does not model, preserved verbatim.
    Unknown(String),
}

impl Resource {
    /// Read the discriminator from a wire `resource_type` string.
    #[must_use]
    pub fn from_wire(s: &str) -> Self {
        match s {
            DECLARATION_SCHEMA => Self::Declaration,
            VALUE_SCHEMA => Self::Value,
            CATEGORY_SCHEMA => Self::Category,
            // Preserved rather than discarded: a consumer can still report an
            // unmodelled resource, and a later version can model it without a
            // migration.
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Render the discriminator back to its wire string.
    #[must_use]
    pub fn as_wire(&self) -> &str {
        match self {
            Self::Declaration => DECLARATION_SCHEMA,
            Self::Value => VALUE_SCHEMA,
            Self::Category => CATEGORY_SCHEMA,
            Self::Unknown(raw) => raw,
        }
    }
}

#[cfg(test)]
#[path = "gts_tests.rs"]
mod gts_tests;

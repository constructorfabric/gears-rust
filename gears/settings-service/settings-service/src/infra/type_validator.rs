// @cpt-dod:cpt-cf-settings-service-dod-typed-value-validation-component:p1
// @cpt-dod:cpt-cf-settings-service-dod-typed-value-validation-traits:p1
//! The Type Validator over the types registry.
//!
//! Generic over any GTS type id. For a setting declared by a call the id
//! passed in is the declaration's `value_type_id` — the catalogue type, or the
//! module-owned one, its values conform to — never the setting key, whose
//! composed type describes nothing about the value's shape.
//!
//! A setting declared by its own published type is the other case: its
//! declaration names its own key as the value type, the value's shape is the
//! `value` of that type, and the type is read from the registry the gear
//! published it to ([`PublishedTypeSource`]). The type describes the record of
//! one value, so the value is checked inside such a record against the type's
//! resolved schema, and whether it is a secret is the type's own
//! `data_classification`.
//!
//! # Two rules the registry does not know
//!
//! Every check here is **hard**. A `format` keyword is an annotation to a
//! JSON Schema validator by default; here it is asserted. A trait rule — a
//! regex that must compile, a reference that must resolve — is not a schema
//! keyword at all; here it rejects the value.
//!
//! # Failing closed
//!
//! Two of the trait rules name something outside the value: the dialect a cron
//! expression is written in, and the source a dynamic enumeration draws its
//! members from. When the gear cannot check what the trait names — a dialect it
//! does not implement, a source this deployment does not know — the value is
//! refused rather than admitted. An uncheckable rule is not an absent one, and
//! accepting silently is how a rule stops being a rule.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::VALUE_PROPERTY;

use crate::domain::error::DomainError;
use crate::domain::validation::{
    FieldViolation, MalformedTrait, TraitSet, TypeReader, TypeValidator, ValidationResult,
    ValueTypeRefusal, cron, guards, is_gear_type_outside_catalogue,
};
use crate::field;
use crate::infra::registry_types::RegistryTypes;

/// A type the registry holds, as the validator reads it: the documents the
/// registry materialized, and what was authored at each level of the chain.
#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredType {
    /// The authored document of the type, then of each type it derives from up
    /// to the root.
    pub authored: Vec<Value>,
    /// The type's schema with its parent chain and every reference inlined.
    pub resolved_schema: Value,
    /// The type's traits, merged across the chain with the defaults its trait
    /// schemas state; `null` or an empty object for a type that has none.
    pub effective_traits: Value,
    /// Whether the type belongs to a tenant, so that not every caller may be
    /// answered with it.
    pub tenant_owned: bool,
}

/// Where the validator fetches types and resolves references.
///
/// A narrower seam than the whole registry client, so the validator's rules can
/// be exercised against a hand-built schema without standing up the registry.
#[async_trait]
pub trait SchemaSource: Send + Sync {
    /// The type, or `None` when no such type is registered — as none is under
    /// an id that is not a well-formed GTS type id.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry cannot be reached;
    /// [`DomainError::Unauthenticated`] or [`DomainError::Unauthorized`] when it
    /// refuses the caller; [`DomainError::Internal`] when it answers without a
    /// document or a level of the chain.
    async fn type_schema(
        &self,
        reader: TypeReader<'_>,
        type_id: &str,
    ) -> Result<Option<RegisteredType>, DomainError>;

    /// Which of `instance_ids` are registered GTS instances, each with the
    /// type id it is registered under, in one lookup.
    ///
    /// What both leaf-bound registry traits ask — an entity reference must
    /// resolve to an instance of its target type, a dynamic-enum member is an
    /// instance of its source — asked once per value over the distinct ids,
    /// never once per leaf and never by listing a source's members. The type
    /// comes back with the instance because the id's spelling is not the
    /// boundary: a type derived from the target spells the target as its
    /// prefix, and so does every instance of it.
    ///
    /// # Errors
    /// As [`Self::type_schema`].
    async fn resolve_instances(
        &self,
        reader: TypeReader<'_>,
        instance_ids: &[&str],
    ) -> Result<HashMap<String, String>, DomainError>;
}

/// A setting's own published type, as the validator reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishedType {
    /// The type's schema with its parent chain and every reference inlined:
    /// the record of one value, whose `value` property is the shape of the
    /// value.
    pub resolved_schema: Value,
    /// The type's traits merged with the base's defaults.
    pub effective_traits: Value,
}

/// Where the validator reads the type of a setting declared by its own
/// published type.
///
/// A seam of its own beside [`SchemaSource`]: such a type reaches the registry
/// through its gear's publication and is read through the registry's
/// platform contract, which answers before any gear's `init`.
#[async_trait]
pub trait PublishedTypeSource: Send + Sync {
    /// The type published under `key`, or `None` when the registry holds none.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry cannot be reached;
    /// [`DomainError::Internal`] when it answers without the documents asked
    /// for.
    async fn published_type(&self, key: &SettingKey) -> Result<Option<PublishedType>, DomainError>;
}

/// The key `type_id` spells when it names a setting declared by its own
/// published type; `None` for every other id.
fn declared_by_type(type_id: &str) -> Option<SettingKey> {
    SettingKey::parse(type_id)
        .ok()
        .filter(SettingKey::is_declared_by_type)
}

/// [`TypeValidator`] over a [`SchemaSource`] — in production, the registry.
pub struct GtsTypeValidator<S = RegistryTypes> {
    source: S,
    published: Option<Arc<dyn PublishedTypeSource>>,
}

/// What a value is checked against, once its type is resolved.
struct Shape {
    validator: jsonschema::Validator,
    traits: TraitSet,
    /// Whether the schema describes the record of a value rather than the
    /// value itself — the schema of a setting's own published type.
    recorded: bool,
}

/// What the registry answered about the ids some values name.
#[derive(Default)]
struct Lookups {
    /// Whether the type's enumeration source is a registered type.
    enum_source_known: bool,
    /// Each registered instance with the type it is registered under.
    registered: HashMap<String, String>,
}

/// The tenant a value is recorded under while its shape is checked.
///
/// A setting's own type describes a whole record: the setting, the tenant,
/// the value. This port is handed the value alone — a Schema Default belongs
/// to no tenant at all — so the record is completed with the nil UUID. The
/// field is this service's own typed column wherever a value is stored, and a
/// type that constrains it is never declared
/// (`reason::RECORD_FIELD_CONSTRAINED`), so nothing is judged on it here.
const NO_TENANT: &str = "00000000-0000-0000-0000-000000000000";

/// The trait set of a setting's own published type.
///
/// Such a type says that its value is a credential in `data_classification`;
/// the trait set every other path reads carries that as `secret`, so it is
/// stated here in those terms.
fn published_traits(mut effective_traits: Value) -> Result<TraitSet, MalformedTrait> {
    let secret = effective_traits
        .get("data_classification")
        .and_then(Value::as_str)
        == Some("secret");
    if let Some(traits) = effective_traits.as_object_mut() {
        traits.insert("secret".to_owned(), Value::Bool(secret));
    }
    TraitSet::from_traits(effective_traits)
}

/// Where the value sits in the record of a setting's own type.
const VALUE_POINTER: &str = "/value";

/// The most string leaves a trait-checked value may hold. The byte cap bounds
/// a value's size; this bounds the work a leaf-bound trait does on it — a
/// parse or a compile per leaf, and a registry lookup per distinct id — so a
/// value of thousands of two-byte strings is refused, not processed.
pub const MAX_TRAIT_LEAVES: usize = 1_000;

impl<S: SchemaSource> GtsTypeValidator<S> {
    /// Validate against the types this source resolves.
    pub fn new(source: S) -> Self {
        Self {
            source,
            published: None,
        }
    }

    /// Also validate against the types of settings declared by their own
    /// published types, read from `published`. Without it such a type is an
    /// unknown one.
    #[must_use]
    pub fn with_published_types(mut self, published: Arc<dyn PublishedTypeSource>) -> Self {
        self.published = Some(published);
        self
    }

    /// The published type `type_id` names, when it is the key of a setting
    /// declared by its own type and a source for such types is bound.
    /// `Ok(None)` sends the id down the ordinary path; `Ok(Some(None))` is
    /// such a key the registry holds no type for.
    async fn published(&self, type_id: &str) -> Result<Option<Option<PublishedType>>, DomainError> {
        let (Some(source), Some(key)) = (self.published.as_ref(), declared_by_type(type_id)) else {
            return Ok(None);
        };
        Ok(Some(source.published_type(&key).await?))
    }

    /// Resolve what a value of `value_type_id` is checked against: the
    /// compiled schema and the trait set. `Ok(Err(_))` is a fault of the type
    /// reported as a violation — unknown, or carrying a malformed trait.
    async fn shape(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<Result<Shape, FieldViolation>, DomainError> {
        if let Some(published) = self.published(value_type_id).await? {
            let Some(published) = published else {
                return Ok(Err(violation_of(unknown_type(value_type_id))));
            };
            let traits = match published_traits(published.effective_traits) {
                Ok(traits) => traits,
                Err(malformed) => return Ok(Err(malformed_trait(value_type_id, &malformed))),
            };
            let validator = jsonschema::options()
                .should_validate_formats(true)
                .build(&published.resolved_schema)
                .map_err(|e| not_a_schema(value_type_id, &e))?;
            return Ok(Ok(Shape {
                validator,
                traits,
                recorded: true,
            }));
        }
        // An unresolvable type is a rejection, not a vacuous pass: a value nobody
        // could check is not a value anybody has accepted.
        let Some(schema) = self.source.type_schema(reader, value_type_id).await? else {
            return Ok(Err(violation_of(unknown_type(value_type_id))));
        };
        // A trait spelled wrongly is the type's fault, reported like an unknown
        // type: a value nobody can classify is not a value anybody has accepted.
        let traits = match traits_of(&schema) {
            Ok(traits) => traits,
            Err(malformed) => return Ok(Err(malformed_trait(value_type_id, &malformed))),
        };
        let validator = compile(&schema).map_err(|e| not_a_schema(value_type_id, &e))?;
        Ok(Ok(Shape {
            validator,
            traits,
            recorded: false,
        }))
    }

    /// Ask the registry what the type's leaf-bound traits need to know about
    /// `values`.
    ///
    /// Dynamic-enum membership and entity references both ask whether an id is
    /// a registered instance: asked once, for every distinct id the values
    /// carry, whatever the number of leaves. A member of a dynamic enumeration
    /// is a registered instance of its source — its own id is looked up, the
    /// members are never listed. A value of more leaves than one may hold is
    /// refused for that, and nothing it names is looked up.
    async fn lookups(
        &self,
        reader: TypeReader<'_>,
        traits: &TraitSet,
        values: &[&Value],
    ) -> Result<Lookups, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-10
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-11
        if traits.dynamic_enum_source.is_none() && traits.entity_reference.is_none() {
            return Ok(Lookups::default());
        }
        let mut ids: Vec<&str> = Vec::new();
        for value in values {
            let leaves = string_leaves(value, "value");
            if leaves.len() <= MAX_TRAIT_LEAVES {
                ids.extend(leaves.into_iter().map(|(_, text)| text));
            }
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Lookups::default());
        }
        let enum_source_known = match traits.dynamic_enum_source.as_deref() {
            Some(source) => self.source.type_schema(reader, source).await?.is_some(),
            None => false,
        };
        let registered = if enum_source_known || traits.entity_reference.is_some() {
            self.source.resolve_instances(reader, &ids).await?
        } else {
            HashMap::new()
        };
        Ok(Lookups {
            enum_source_known,
            registered,
        })
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-11
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-10
    }

    /// The source, for a test that counts what it was asked.
    #[cfg(test)]
    pub const fn source(&self) -> &S {
        &self.source
    }
}

/// The longest value type id a refusal repeats: the longest a GTS id may be.
/// A longer one is no GTS id, so no type is registered under it, and its
/// refusal says so without repeating it: a refusal is a line in a problem
/// document and in a reconcile report, not a copy of what was sent.
const VALUE_TYPE_ID_MAX_BYTES: usize = gts::GTS_ID_MAX_LENGTH;

/// The refusal of an id longer than any GTS id, in fixed text.
fn overlong_id(value_type_id: &str) -> ValueTypeRefusal {
    ValueTypeRefusal::Unknown(format!(
        "a GTS type id is at most {VALUE_TYPE_ID_MAX_BYTES} bytes long; this one is {}, so no \
         type is registered under it",
        value_type_id.len()
    ))
}

/// The refusal of an id no type is registered under.
fn unknown_type(value_type_id: &str) -> ValueTypeRefusal {
    ValueTypeRefusal::Unknown(format!("`{value_type_id}` is not a registered GTS type"))
}

/// A refusal of the type as the violation a value check reports it by: a
/// fault of `value_type_id`, under the refusal's own code.
fn violation_of(refusal: ValueTypeRefusal) -> FieldViolation {
    match DomainError::from(refusal) {
        DomainError::Validation {
            field,
            code,
            message,
        } => FieldViolation {
            field,
            code,
            message,
        },
        // `From<ValueTypeRefusal>` builds a validation fault and nothing else.
        other => FieldViolation {
            field: "value_type_id".to_owned(),
            code: field::VALUE_TYPE_UNKNOWN,
            message: other.wire_message(),
        },
    }
}

/// The fault of a registered type whose schema does not build.
fn not_a_schema(value_type_id: &str, reason: &jsonschema::ValidationError<'_>) -> DomainError {
    DomainError::Internal {
        diagnostic: format!(
            "GTS type `{value_type_id}` is not a valid JSON Schema (catalogue drift): {reason}"
        ),
    }
}

/// The trait set of a resolved type, every level's trait blocks checked for
/// shape first: a merge drops a block that is not an object, and a type read
/// as having no traits is a type read as not secret.
fn traits_of(schema: &RegisteredType) -> Result<TraitSet, MalformedTrait> {
    for level in &schema.authored {
        TraitSet::check_declared(level.get("x-gts-traits"), level.get("x-gts-traits-schema"))?;
    }
    let mut traits = TraitSet::from_traits(schema.effective_traits.clone())?;
    traits.tenant_owned = schema.tenant_owned;
    Ok(traits)
}

/// The violation a type whose `x-gts-traits` is not well-formed produces.
///
/// Reported on `value_type_id`, as an unknown type is: the fault is the type's,
/// and the declaration is what named it.
fn malformed_trait(value_type_id: &str, malformed: &MalformedTrait) -> FieldViolation {
    FieldViolation {
        field: "value_type_id".to_owned(),
        code: field::VALUE_TYPE_MALFORMED,
        message: format!(
            "`{value_type_id}` carries a malformed trait (catalogue drift): {malformed}"
        ),
    }
}

/// Whether the type itself is marked abstract, by its own authored document; a
/// type derived from an abstract one does not carry the mark and is concrete.
fn is_abstract(schema: &RegisteredType) -> bool {
    schema
        .authored
        .first()
        .is_some_and(|own| own.get("x-gts-abstract") == Some(&Value::Bool(true)))
}

/// The validator of a resolved type, over the schema the registry resolved:
/// the parent chain and every `gts://` reference are inlined there, so a type
/// that takes a shape from another one is checked against that shape. `format`
/// keywords are asserted, not annotated: `uri`, `ipv4` and their kind reject a
/// value that does not match, exactly as `type` or `maximum` would.
fn compile(
    schema: &RegisteredType,
) -> Result<jsonschema::Validator, jsonschema::ValidationError<'static>> {
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema.resolved_schema)
}

/// The most characters of the schema builder's reason a refusal repeats. The
/// reason can quote the part of the schema it stopped at, and a refusal is a
/// line in a problem document and in a reconcile report, not a copy of the
/// schema.
const BUILD_REASON_MAX_CHARS: usize = 300;

#[async_trait]
impl<S: SchemaSource> TypeValidator for GtsTypeValidator<S> {
    async fn ensure_value_type(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<Result<(), ValueTypeRefusal>, DomainError> {
        // An id longer than any GTS id names no type, and is refused before
        // anything repeats it.
        if value_type_id.len() > VALUE_TYPE_ID_MAX_BYTES {
            return Ok(Err(overlong_id(value_type_id)));
        }
        // The identifier first: a setting key or the setting base is refused
        // for what it names, registered or not, without a round trip.
        if is_gear_type_outside_catalogue(value_type_id) {
            return Ok(Err(ValueTypeRefusal::NotAValueType(format!(
                "`{value_type_id}` is not a value type: among this service's own types only \
                 the catalogue `{}*` describes the shape of a value",
                settings_service_sdk::catalogue::value_type_prefix()
            ))));
        }
        let Some(schema) = self.source.type_schema(reader, value_type_id).await? else {
            return Ok(Err(unknown_type(value_type_id)));
        };
        if is_abstract(&schema) {
            return Ok(Err(ValueTypeRefusal::NotAValueType(format!(
                "`{value_type_id}` is an abstract type and describes no value a setting \
                 could hold"
            ))));
        }
        // A type whose schema does not build can check no value. Refused
        // here, while the declaration can still name another type; a value
        // of a row already stored with such a type meets it as an internal
        // fault in `validate_value`, as before. The builder's own reason is
        // part of the answer, so the refusal says what did not build instead
        // of guessing one cause; it speaks of the registered schema of the
        // type the caller named, and is cut to a bounded length.
        if let Err(reason) = compile(&schema) {
            let reason: String = reason
                .to_string()
                .chars()
                .take(BUILD_REASON_MAX_CHARS)
                .collect();
            return Ok(Err(ValueTypeRefusal::Unsupported(format!(
                "`{value_type_id}` is registered, but its schema does not build into a \
                 validator in this service, so no value of it could be checked: {reason}"
            ))));
        }
        Ok(Ok(()))
    }

    async fn validate_value(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
        value: &Value,
    ) -> Result<ValidationResult, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-3
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-4
        // The guards first, before anything is resolved: a value over the cap
        // or carrying a non-canonical number is refused whatever shape it has,
        // and asking the registry about it would only cost a round trip.
        if let Err(violation) = guards::check(value) {
            return Ok(ValidationResult::refused(violation));
        }
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-4
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-3
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-1
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-2
        let shape = match self.shape(reader, value_type_id).await? {
            Ok(shape) => shape,
            Err(violation) => return Ok(ValidationResult::refused(violation)),
        };
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-2
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-1
        let lookups = self.lookups(reader, &shape.traits, &[value]).await?;
        Ok(check(value_type_id, &shape, &lookups, value))
    }

    async fn validate_values(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
        values: &[&Value],
    ) -> Result<Vec<ValidationResult>, DomainError> {
        // As for one value, with the type and every reference the values make
        // read once for all of them.
        let guarded: Vec<Result<(), FieldViolation>> =
            values.iter().map(|value| guards::check(value)).collect();
        let sound: Vec<&Value> = values
            .iter()
            .zip(&guarded)
            .filter(|(_, guard)| guard.is_ok())
            .map(|(value, _)| *value)
            .collect();
        if sound.is_empty() {
            return Ok(guarded
                .into_iter()
                .filter_map(Result::err)
                .map(ValidationResult::refused)
                .collect());
        }
        let shape = self.shape(reader, value_type_id).await?;
        let lookups = match &shape {
            Ok(shape) => self.lookups(reader, &shape.traits, &sound).await?,
            Err(_) => Lookups::default(),
        };
        Ok(values
            .iter()
            .zip(guarded)
            .map(|(value, guard)| match (guard, &shape) {
                (Err(violation), _) => ValidationResult::refused(violation),
                (Ok(()), Err(violation)) => ValidationResult::refused(violation.clone()),
                (Ok(()), Ok(shape)) => check(value_type_id, shape, &lookups, value),
            })
            .collect())
    }

    async fn resolve_traits(
        &self,
        reader: TypeReader<'_>,
        value_type_id: &str,
    ) -> Result<TraitSet, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-1
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-2
        // A type that cannot be resolved is an error, never an empty set: an
        // empty set would classify a secret-trait type as public.
        if let Some(published) = self.published(value_type_id).await? {
            let published =
                published.ok_or_else(|| DomainError::from(unknown_type(value_type_id)))?;
            return published_traits(published.effective_traits).map_err(|malformed| {
                let violation = malformed_trait(value_type_id, &malformed);
                DomainError::Validation {
                    field: violation.field,
                    code: violation.code,
                    message: violation.message,
                }
            });
        }
        let schema = self
            .source
            .type_schema(reader, value_type_id)
            .await?
            .ok_or_else(|| DomainError::from(unknown_type(value_type_id)))?;
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-2
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-1
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-3
        // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-4
        // Merged across the inheritance chain, so a trait declared on a base
        // reaches every derived type; the raw object travels with the
        // interpreted flags for rendering.
        // A misspelt trait fails here, never defaults: the caller of this port
        // classifies a declaration on `secret`, and an empty or guessed answer
        // would store a credential as public data.
        traits_of(&schema).map_err(|malformed| {
            let violation = malformed_trait(value_type_id, &malformed);
            DomainError::Validation {
                field: violation.field,
                code: violation.code,
                message: violation.message,
            }
        })
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-4
        // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-resolve-traits:p1:inst-tvv-traits-3
    }
}

/// Every fault the type's own schema finds in the value, each reported once.
fn structural_violations(value_type_id: &str, shape: &Shape, value: &Value) -> Vec<FieldViolation> {
    let mut violations = Vec::new();
    // What `violations` already reports, so a repeated fault is found
    // without reading the list again: a value may break its type in
    // thousands of places.
    let mut reported = HashSet::new();

    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-5
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-6
    // A setting's own type describes the record of a value, so the value
    // is checked inside one and the fault's position is reported without
    // it: `value/a`, whichever kind of type refused it.
    let record;
    let instance = if shape.recorded {
        record = serde_json::json!({
            "type": value_type_id,
            "tenant_id": NO_TENANT,
            VALUE_PROPERTY: value,
        });
        &record
    } else {
        value
    };
    for error in shape.validator.iter_errors(instance) {
        let code = match error.kind() {
            jsonschema::error::ValidationErrorKind::Format { .. } => field::VALUE_FORMAT,
            _ => field::VALUE_SCHEMA,
        };
        let position = error.instance_path().to_string();
        let position = if shape.recorded {
            let Some(below) = position.strip_prefix(VALUE_POINTER) else {
                // The type refuses the record itself: it asks for a
                // subject, or names another setting in `type`. That is a
                // fault of the type, and no value could pass it.
                violations.push(FieldViolation {
                    field: "value_type_id".to_owned(),
                    code: field::VALUE_TYPE_MALFORMED,
                    message: format!(
                        "`{value_type_id}` refuses the record of every value at `{}`: {}",
                        if position.is_empty() { "/" } else { &position },
                        error.masked()
                    ),
                });
                continue;
            };
            below.to_owned()
        } else {
            position
        };
        // Masked: the rule is named and `field` gives the position, but
        // the instance is not repeated. The message reaches a 400, a batch
        // item and a log line, and the value may be a credential or
        // personal data — a secret that fails its type is still a secret.
        let violation = FieldViolation {
            field: format!("value{position}"),
            code,
            message: error.masked().to_string(),
        };
        // A derived type repeats a rule of its base — `value` is an object
        // in both — and the resolved schema states it once per level. One
        // fault is reported once.
        if reported.insert(violation.clone()) {
            violations.push(violation);
        }
    }
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-6
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-5
    violations
}

/// Check one value against a resolved type, with what the registry answered
/// for the ids it names already in hand.
fn check(value_type_id: &str, shape: &Shape, lookups: &Lookups, value: &Value) -> ValidationResult {
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-12
    let mut violations = structural_violations(value_type_id, shape, value);

    // @cpt-dod:cpt-cf-settings-service-dod-typed-value-validation-rules:p1
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-7
    // Trait rules apply to the string leaves a trait describes, collected
    // once and only when a trait asks for them. Their count is bounded as
    // the bytes are: each leaf costs a parse or a compile, and each distinct
    // id a registry lookup, so a value of thousands of two-byte strings is
    // refused rather than processed.
    let traits = &shape.traits;
    let leaves = if traits.is_leaf_bound() {
        string_leaves(value, "value")
    } else {
        Vec::new()
    };
    if leaves.len() > MAX_TRAIT_LEAVES {
        violations.push(FieldViolation {
            field: "value".to_owned(),
            code: field::VALUE_TOO_MANY_LEAVES,
            message: format!(
                "a value of a trait-checked type holds at most {MAX_TRAIT_LEAVES} strings; this \
                 one holds {}",
                leaves.len()
            ),
        });
        return ValidationResult { violations };
    }
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-8
    if let Some(dialect) = traits.cron_dialect.as_deref() {
        for (path, text) in &leaves {
            if cron::is_known(dialect) {
                if let Err(reason) = cron::parse(text) {
                    violations.push(FieldViolation {
                        field: path.clone(),
                        code: field::VALUE_CRON_INVALID,
                        message: format!("not a cron expression: {reason}"),
                    });
                }
            } else {
                violations.push(FieldViolation {
                    field: path.clone(),
                    code: field::VALUE_CRON_DIALECT_UNKNOWN,
                    message: format!(
                        "the type declares the cron dialect `{dialect}`, which this service \
                         cannot check; the value is refused rather than admitted unchecked"
                    ),
                });
            }
        }
    }
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-8
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-9
    if traits.regex {
        for (path, text) in &leaves {
            if let Err(e) = regex::Regex::new(text) {
                violations.push(FieldViolation {
                    field: path.clone(),
                    code: field::VALUE_REGEX_INVALID,
                    message: format!("regular expression does not compile: {e}"),
                });
            }
        }
    }
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-9
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-10
    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-11
    // Membership and reference are decided on the type an id is registered
    // under, never on the id's spelling. A source this deployment does not
    // know refuses every leaf: an unknown membership is not an empty rule.
    if let Some(source) = traits.dynamic_enum_source.as_deref() {
        for (path, text) in &leaves {
            if !lookups.enum_source_known {
                violations.push(FieldViolation {
                    field: path.clone(),
                    code: field::VALUE_ENUM_SOURCE_UNKNOWN,
                    message: format!(
                        "the type draws its members from `{source}`, which this deployment \
                         does not know; the value is refused rather than admitted unchecked"
                    ),
                });
            } else if lookups.registered.get(*text).is_none_or(|of| of != source) {
                violations.push(FieldViolation {
                    field: path.clone(),
                    code: field::VALUE_NOT_IN_ENUM,
                    message: format!("`{text}` is not a registered member of `{source}`"),
                });
            }
        }
    }
    if let Some(target_type) = traits.entity_reference.as_deref() {
        for (path, id) in &leaves {
            if lookups
                .registered
                .get(*id)
                .is_none_or(|of| of != target_type)
            {
                violations.push(FieldViolation {
                    field: path.clone(),
                    code: field::VALUE_REFERENCE_UNRESOLVED,
                    message: format!(
                        "`{id}` does not resolve to a registered instance of `{target_type}`"
                    ),
                });
            }
        }
    }
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-11
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-10
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-7
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-12

    // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-13
    ValidationResult { violations }
    // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-validate:p1:inst-tvv-val-13
}

/// Every string in a value with its JSON-pointer position below `root`.
fn string_leaves<'v>(value: &'v Value, root: &str) -> Vec<(String, &'v str)> {
    let mut out = Vec::new();
    collect_strings(value, root, &mut out);
    out
}

fn collect_strings<'v>(value: &'v Value, path: &str, out: &mut Vec<(String, &'v str)>) {
    match value {
        Value::String(s) => out.push((path.to_owned(), s.as_str())),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_strings(item, &format!("{path}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_strings(v, &format!("{path}/{k}"), out);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
#[path = "type_validator_tests.rs"]
mod type_validator_tests;
